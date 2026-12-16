//! Memory-store tests (moved from the pre-split single file).

#[allow(clippy::module_inception)]
mod tests {
    use super::super::*;
    use crate::graph::RelationKind;
    use crate::rank::RankWeights;
    use crate::rank::{FusionMode, RecallQuery};
    use primecortex_provider::embeddings::Embedder as _;
    use primecortex_types::{MemoryEntry, MemoryKind};

    const NOW: i64 = 1_700_000_000;
    const DAY: i64 = 24 * 3600;

    fn entry(kind: MemoryKind, text: &str, conf: f32, used: i64) -> MemoryEntry {
        let mut e = MemoryEntry::new(kind, text);
        e.confidence = conf;
        e.created_at = used - 10 * DAY;
        e.last_used_at = used;
        e
    }

    fn filler_store() -> MemoryStore {
        // Filler rows give BM25 a sane IDF so text relevance differentiates.
        let store = MemoryStore::in_memory().expect("store");
        for i in 0..20 {
            let mut f = MemoryEntry::new(
                MemoryKind::Fact,
                format!("filler doc {i} gardening cooking travel music"),
            );
            f.confidence = 0.5;
            f.last_used_at = NOW;
            store.upsert(&f).expect("filler");
        }
        store
    }

    #[test]
    fn upsert_then_text_recall_still_works() {
        let store = MemoryStore::in_memory().expect("store");
        store
            .upsert(&MemoryEntry::new(
                MemoryKind::Lesson,
                "always run cargo clippy before committing",
            ))
            .expect("upsert");
        store
            .upsert(&MemoryEntry::new(
                MemoryKind::Fact,
                "the workspace uses edition 2024",
            ))
            .expect("upsert");
        assert_eq!(store.len().expect("len"), 2);
        let hits = store.recall("clippy", 5).expect("recall");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].text.contains("clippy"));
    }

    #[test]
    fn recall_last_term_prefix_finds_longer_token() {
        let store = filler_store();
        store
            .upsert(&entry(MemoryKind::Fact, "configuration handbook", 0.9, NOW))
            .expect("target");
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "handbook banana split peanut walnut extra filler words here today now",
                0.9,
                NOW,
            ))
            .expect("weak");

        // Multi-term: last term `conf` prefix-expands to `configuration`;
        // the target (short doc, rare expanded term) must outrank the
        // `handbook`-only entry, which matched only the exact first term.
        let hits = store.recall("handbook conf", 5).expect("prefix recall");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].text, "configuration handbook");
        assert!(hits[1].text.starts_with("handbook banana"));

        // Single-token type-ahead finds the longer token directly.
        let hits = store.recall("conf", 5).expect("single prefix recall");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].text, "configuration handbook");
    }

    #[test]
    fn reinforce_raises_confidence() {
        let store = MemoryStore::in_memory().expect("store");
        let mut e = MemoryEntry::new(MemoryKind::Fact, "ephemeral");
        e.confidence = 0.5;
        let id = e.id.to_string();
        store.upsert(&e).expect("upsert");
        store.reinforce(&id).expect("reinforce");
        let hits = store.recall("", 5).expect("recall");
        assert!(hits[0].confidence > 0.5);
    }

    #[test]
    fn hybrid_ranking_prefers_relevant_fresh_confident() {
        let store = filler_store();
        // Strong text match (all three query terms), fresh, confident.
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration rollback plan",
                0.9,
                NOW,
            ))
            .expect("a");
        // Weak text match (one term), equally fresh/confident.
        store
            .upsert(&entry(MemoryKind::Fact, "database", 0.9, NOW))
            .expect("b");
        // Strong text match but stale and unconfident.
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration rollback notes",
                0.1,
                NOW - 180 * DAY,
            ))
            .expect("c");
        let query = RecallQuery::at("database migration rollback", NOW);
        let hits = store.recall_scored(&query, 3).expect("recall");
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].entry.text, "database migration rollback plan");
        assert_eq!(hits[2].entry.confidence, 0.1);
        assert!(hits[0].score.total > hits[1].score.total);
        assert!(hits[1].score.total > hits[2].score.total);
        assert!(hits[0].score.text >= hits[1].score.text);
        assert!(hits[0].score.recency > hits[2].score.recency);
    }

    #[test]
    fn weights_can_make_recency_decide() {
        let store = filler_store();
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration rollback plan",
                0.9,
                NOW - 180 * DAY,
            ))
            .expect("old strong");
        store
            .upsert(&entry(MemoryKind::Fact, "database", 0.9, NOW))
            .expect("fresh weak");
        // Text term disabled: freshness alone must flip the order.
        let mut query = RecallQuery::at("database migration rollback", NOW);
        query.weights = RankWeights {
            text: 0.0,
            recency: 1.0,
            confidence: 0.0,
            tag: 0.0,
            vector: 0.0,
            graph: 0.0,
            entity: 0.0,
            utility: 0.0,
            fusion: FusionMode::WeightedSum,
            sigmoid_bm25: false,
        };
        let hits = store.recall_scored(&query, 2).expect("recall");
        assert_eq!(hits[0].entry.text, "database");
    }

    #[test]
    fn tag_filter_excludes_non_matching() {
        let store = MemoryStore::in_memory().expect("store");
        let mut a = entry(MemoryKind::Fact, "deploy uses blue green", 0.9, NOW);
        a.tags = vec!["project:example".into()];
        let mut b = entry(MemoryKind::Fact, "deploy checklist", 0.9, NOW);
        b.tags = vec!["project:other".into()];
        store.upsert(&a).expect("a");
        store.upsert(&b).expect("b");
        let mut query = RecallQuery::at("deploy", NOW);
        query.tags = vec!["project:example".into()];
        let hits = store.recall_scored(&query, 5).expect("recall");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry.text, "deploy uses blue green");
        // Empty query + tag filter behaves the same way.
        let mut q2 = RecallQuery::at("", NOW);
        q2.tags = vec!["PROJECT:OTHER".into()];
        let hits2 = store.recall_scored(&q2, 5).expect("recall");
        assert_eq!(hits2.len(), 1);
    }

    #[test]
    fn dedup_merges_same_normalized_text_and_kind() {
        let store = MemoryStore::in_memory().expect("store");
        let first = entry(MemoryKind::Lesson, "Always run CLIPPY!", 0.5, NOW - DAY);
        let first_id = first.id.to_string();
        store.upsert(&first).expect("first");
        let mut dupe = entry(MemoryKind::Lesson, "always  run clippy", 0.6, NOW);
        dupe.tags = vec!["ci".into()];
        let kept = store.upsert(&dupe).expect("dupe");
        assert_eq!(kept, first_id, "merge must keep the surviving row id");
        assert_eq!(store.len().expect("len"), 1);
        let merged = store.get(&first_id).expect("get").expect("row");
        assert!(
            (merged.confidence - 0.68).abs() < 1e-6,
            "max(0.5,0.6)+0.08: {}",
            merged.confidence
        );
        assert_eq!(merged.last_used_at, NOW);
        assert_eq!(merged.tags, vec!["ci".to_owned()]);
        // Same text, different kind: NOT a duplicate.
        store
            .upsert(&entry(MemoryKind::Fact, "always run clippy", 0.5, NOW))
            .expect("other kind");
        assert_eq!(store.len().expect("len"), 2);
        // Text normalizing to empty never dedups.
        store
            .upsert(&entry(MemoryKind::Fact, "!!!", 0.5, NOW))
            .expect("bang1");
        store
            .upsert(&entry(MemoryKind::Fact, "???", 0.5, NOW))
            .expect("bang2");
        assert_eq!(store.len().expect("len"), 4);
    }

    #[test]
    fn decay_stale_lowers_old_confidence_only() {
        let store = MemoryStore::in_memory().expect("store");
        store
            .upsert(&entry(MemoryKind::Fact, "fresh fact", 0.8, NOW))
            .expect("fresh");
        store
            .upsert(&entry(MemoryKind::Fact, "stale fact", 0.8, NOW - 60 * DAY))
            .expect("stale");
        let changed = store
            .decay_stale(NOW, 30 * DAY, 7 * DAY, 0.0)
            .expect("decay");
        assert_eq!(changed, 1);
        let all = store.recall("", 5).expect("recall");
        let stale = all
            .iter()
            .find(|e| e.text == "stale fact")
            .expect("stale row");
        let fresh = all
            .iter()
            .find(|e| e.text == "fresh fact")
            .expect("fresh row");
        // 60 days at 30-day half-life -> factor 0.25 -> 0.8 * 0.25 = 0.2
        assert!(
            (stale.confidence - 0.2).abs() < 1e-5,
            "stale conf {}",
            stale.confidence
        );
        assert_eq!(fresh.confidence, 0.8);
    }

    #[test]
    fn relations_round_trip_and_filters() {
        let store = MemoryStore::in_memory().expect("store");
        let a = entry(MemoryKind::Fact, "alpha fact", 0.9, NOW);
        let b = entry(MemoryKind::Fact, "beta fact", 0.9, NOW);
        let c = entry(MemoryKind::Fact, "gamma fact", 0.9, NOW);
        for e in [&a, &b, &c] {
            store.upsert(e).expect("upsert");
        }
        let (a_id, b_id, c_id) = (a.id.to_string(), b.id.to_string(), c.id.to_string());
        store
            .add_relation(&a_id, RelationKind::Supports, &b_id, 0.7)
            .expect("rel1");
        store
            .add_relation(&a_id, RelationKind::Contradicts, &c_id, 0.3)
            .expect("rel2");
        store
            .add_relation(&c_id, RelationKind::Supersedes, &b_id, 0.9)
            .expect("rel3");
        // Re-adding replaces the weight.
        store
            .add_relation(&a_id, RelationKind::Supports, &b_id, 0.8)
            .expect("rel1b");

        let out = store.relations_of(&a_id).expect("of");
        assert_eq!(out.len(), 2);
        assert!(
            out.iter()
                .any(|r| r.relation == RelationKind::Supports && (r.weight - 0.8).abs() < 1e-6)
        );
        let incoming = store.relations_to(&b_id).expect("to");
        assert_eq!(incoming.len(), 2);
        let contra = store
            .relations_by_kind(RelationKind::Contradicts)
            .expect("by kind");
        assert_eq!(contra.len(), 1);
        assert_eq!(contra[0].target_id, c_id);
        // Self-edges and unknown endpoints are rejected.
        assert!(
            store
                .add_relation(&a_id, RelationKind::Supports, &a_id, 0.5)
                .is_err()
        );
        assert!(
            store
                .add_relation(&a_id, RelationKind::Supports, "nope", 0.5)
                .is_err()
        );
    }

    #[tokio::test]
    async fn backfill_persists_embeddings_and_second_run_is_noop() {
        use primecortex_provider::embeddings::FakeEmbedder;
        let store = MemoryStore::in_memory().expect("store");
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration plan",
                0.9,
                NOW,
            ))
            .expect("a");
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "gardening cooking notes",
                0.9,
                NOW,
            ))
            .expect("b");
        let emb = FakeEmbedder::default();
        let done = store.backfill_embeddings(&emb).await.expect("backfill");
        assert_eq!(done, 2);
        let hits = store.recall("", 10).expect("recall");
        for h in &hits {
            let v = h.embedding.as_ref().expect("embedding persisted");
            assert_eq!(v.len(), 64);
        }
        // Idempotent: matching-dimension vectors are left alone.
        let again = store
            .backfill_embeddings(&emb)
            .await
            .expect("backfill again");
        assert_eq!(again, 0);
    }

    #[tokio::test]
    async fn vector_recall_surfaces_semantic_hit_text_misses() {
        use primecortex_provider::embeddings::FakeEmbedder;
        let store = filler_store();
        let emb = FakeEmbedder::default();
        // Shares the query vocabulary (vector-close, but no exact query
        // term "rollback" for text search to match on its own).
        let hit_text = "database migration plan deployment checklist";
        store
            .upsert(&entry(MemoryKind::Fact, hit_text, 0.9, NOW))
            .expect("hit");
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "gardening cooking travel music recipes",
                0.9,
                NOW,
            ))
            .expect("far");
        let done = store.backfill_embeddings(&emb).await.expect("backfill");
        assert!(done >= 2);

        // Text-only recall for "rollback" finds nothing (no entry contains it).
        let text_only = store.recall("rollback", 10).expect("text recall");
        assert!(text_only.is_empty(), "text alone must miss: {text_only:?}");

        // With a query vector, the vocabulary-close entry surfaces.
        let qv = emb.embed("database migration rollback").await.expect("qv");
        let mut query = RecallQuery::at("rollback", NOW).with_query_vector(qv);
        query.weights.vector = 0.5;
        let hits = store.recall_scored(&query, 10).expect("hybrid recall");
        assert!(
            hits.iter().any(|h| h.entry.text == hit_text),
            "vector hit must surface: {:?}",
            hits.iter().map(|h| &h.entry.text).collect::<Vec<_>>()
        );
        let hit = hits
            .iter()
            .find(|h| h.entry.text == hit_text)
            .expect("hit present");
        assert!(hit.cosine.expect("cosine present") > 0.3);
        assert!(
            hit.score.vector > 0.5,
            "vector term mapped: {}",
            hit.score.vector
        );

        // Same query with vector weight 0.0 stays pure text: no hit.
        let mut text_only_q = RecallQuery::at("rollback", NOW);
        text_only_q.weights.vector = 0.0;
        let hits = store.recall_scored(&text_only_q, 10).expect("text only");
        assert!(hits.is_empty(), "vector weight 0 must keep pure text");
    }

    #[tokio::test]
    async fn without_query_vector_recall_is_unchanged_text() {
        use primecortex_provider::embeddings::FakeEmbedder;
        let store = filler_store();
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration rollback plan",
                0.9,
                NOW,
            ))
            .expect("a");
        let emb = FakeEmbedder::default();
        store.backfill_embeddings(&emb).await.expect("backfill");
        // No query vector: embeddings present but ignored — same order
        // as the text hybrid (fresh strong hit first).
        let query = RecallQuery::at("database migration rollback", NOW);
        let hits = store.recall_scored(&query, 3).expect("recall");
        assert_eq!(hits[0].entry.text, "database migration rollback plan");
        assert!(hits.iter().all(|h| h.cosine.is_none()));
        assert!(hits.iter().all(|h| h.score.vector == 0.0));
    }

    #[test]
    fn temp_file_store_persists_and_reopens() {
        let dir = std::env::temp_dir().join(format!("pc-learn-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("memory.db");
        {
            let store = MemoryStore::open(&path).expect("open");
            store
                .upsert(&entry(MemoryKind::Lesson, "persist across opens", 0.7, NOW))
                .expect("upsert");
        }
        {
            // Reopen: loading must be lossless.
            let store = MemoryStore::open(&path).expect("reopen");
            assert_eq!(store.len().expect("len"), 1);
            let hits = store.recall("persist", 5).expect("recall");
            assert_eq!(hits.len(), 1);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Pin: a same-id replace must not leave ghost terms behind — the
    /// old text simply stops matching (the index is derived from the
    /// stored text at recall time, so this holds by construction).
    #[test]
    fn same_id_upsert_replaces_text_without_ghost_terms() {
        let store = MemoryStore::in_memory().expect("store");
        let mut e = entry(MemoryKind::Fact, "alpha beta sharedterm", 0.9, NOW);
        let id = e.id.to_string();
        store.upsert(&e).expect("first insert");
        e.text = "gamma delta sharedterm".to_owned();
        store.upsert(&e).expect("same-id replace");
        assert_eq!(store.len().expect("len"), 1);
        let hits = store.recall("gamma", 5).expect("recall new term");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].text.contains("gamma"));
        // Recalling the OLD term simply finds nothing.
        let old = store
            .recall("beta", 5)
            .expect("recall old term must not error");
        assert!(old.is_empty(), "old term gone after replace: {old:?}");
        let shared = store
            .recall("sharedterm", 5)
            .expect("recall shared term must not error");
        assert_eq!(shared.len(), 1);
        // A second rotation stays clean too.
        let mut e2 = store.get(&id).expect("get").expect("row");
        e2.text = "epsilon zeta sharedterm".to_owned();
        store.upsert(&e2).expect("second same-id replace");
        assert_eq!(store.recall("epsilon", 5).expect("epsilon").len(), 1);
        assert!(store.recall("gamma", 5).expect("gamma gone").is_empty());
        assert_eq!(
            store.recall("sharedterm", 5).expect("shared again").len(),
            1
        );
        assert_eq!(store.len().expect("len"), 1);
    }

    /// Pin: the runtime dedup merge must re-point the retired row's
    /// relations at the survivor (no dangling edges) and merge the
    /// counts instead of silently dropping the incoming side.
    #[test]
    fn dedup_merge_repoints_relations_and_merges_counts() {
        let store = MemoryStore::in_memory().expect("store");
        let mut survivor = entry(MemoryKind::Fact, "alpha fact", 0.5, NOW - DAY);
        survivor.tags = vec!["keep".to_owned()];
        survivor.importance = Some(3);
        survivor.insight_count = Some(2);
        let survivor_id = survivor.id.to_string();
        store.upsert(&survivor).expect("survivor");
        let mut stray = entry(MemoryKind::Fact, "beta fact", 0.9, NOW);
        let stray_id = stray.id.to_string();
        store.upsert(&stray).expect("stray row");
        let x = entry(MemoryKind::Fact, "gamma fact", 0.9, NOW);
        let x_id = x.id.to_string();
        let y = entry(MemoryKind::Fact, "delta fact", 0.9, NOW);
        let y_id = y.id.to_string();
        store.upsert(&x).expect("x");
        store.upsert(&y).expect("y");
        // Edges of the stray row (and a colliding survivor edge).
        store
            .add_relation(&stray_id, RelationKind::Supports, &x_id, 0.9)
            .expect("stray->x");
        store
            .add_relation(&survivor_id, RelationKind::Supports, &x_id, 0.3)
            .expect("survivor->x");
        store
            .add_relation(&y_id, RelationKind::Extends, &stray_id, 0.6)
            .expect("y->stray");
        store
            .add_relation(&stray_id, RelationKind::Supports, &survivor_id, 0.8)
            .expect("stray->survivor (becomes self-edge, dropped)");

        // Re-upsert the stray's id with the survivor's normalized text:
        // this is the merge path.
        stray.text = "ALPHA fact!!".to_owned();
        stray.confidence = 0.7;
        stray.tags = vec!["plus".to_owned()];
        stray.importance = Some(7);
        stray.insight_count = Some(4);
        let kept = store.upsert(&stray).expect("merge upsert");
        assert_eq!(kept, survivor_id);
        assert!(store.get(&stray_id).expect("get stray").is_none());
        assert!(store.relations_of(&stray_id).expect("of stray").is_empty());
        assert!(store.relations_to(&stray_id).expect("to stray").is_empty());

        let merged = store.get(&survivor_id).expect("get").expect("survivor");
        assert_eq!(merged.importance, Some(7), "importance = max(3, 7)");
        assert_eq!(merged.insight_count, Some(6), "insight_count = 2 + 4");
        assert!(
            (merged.confidence - 0.78).abs() < 1e-6,
            "max(0.5, 0.7) + 0.08: {}",
            merged.confidence
        );
        assert_eq!(merged.last_used_at, NOW, "last_used_at = max");
        assert_eq!(merged.created_at, survivor.created_at, "created_at = min");
        assert!(merged.tags.iter().any(|t| t == "keep"));
        assert!(merged.tags.iter().any(|t| t == "plus"));

        let out = store.relations_of(&survivor_id).expect("of survivor");
        assert_eq!(out.len(), 1, "no self-edge, one survivor edge: {out:?}");
        assert_eq!(out[0].relation, RelationKind::Supports);
        assert_eq!(out[0].target_id, x_id);
        assert!(
            (out[0].weight - 0.9).abs() < 1e-6,
            "collision keeps max weight"
        );
        let incoming = store.relations_to(&survivor_id).expect("to survivor");
        assert_eq!(incoming.len(), 1, "y->stray re-pointed: {incoming:?}");
        assert_eq!(incoming[0].entry_id, y_id);
        assert_eq!(incoming[0].relation, RelationKind::Extends);
    }

    /// Pin: `decay_stale` is absolute (anchor-based), so repeated calls
    /// with the same evidence are idempotent instead of compounding
    /// (0.8 -> 0.2 -> 0.05 -> 0.0125).
    #[test]
    fn decay_stale_is_absolute_and_idempotent() {
        let store = MemoryStore::in_memory().expect("store");
        let stale = entry(MemoryKind::Fact, "stale fact", 0.8, NOW - 60 * DAY);
        let stale_id = stale.id.to_string();
        store.upsert(&stale).expect("stale");
        let fresh = entry(MemoryKind::Fact, "fresh fact", 0.8, NOW);
        let fresh_id = fresh.id.to_string();
        store.upsert(&fresh).expect("fresh");

        let first = store
            .decay_stale(NOW, 30 * DAY, 7 * DAY, 0.0)
            .expect("decay 1");
        assert_eq!(first, 1);
        let conf = |s: &MemoryStore| s.get(&stale_id).expect("get").expect("row").confidence;
        assert!((conf(&store) - 0.2).abs() < 1e-5, "0.8 * 0.25");
        for _ in 0..2 {
            let again = store
                .decay_stale(NOW, 30 * DAY, 7 * DAY, 0.0)
                .expect("decay again");
            assert_eq!(again, 0, "same evidence must be a no-op");
            assert!((conf(&store) - 0.2).abs() < 1e-5, "no compounding");
        }
        // Later instant: absolute from the anchor (90 d -> factor 0.125
        // -> 0.1), not compounded off the already-decayed 0.2. The
        // formerly fresh entry is now 30 d old (factor 0.5 -> 0.4),
        // so both rows change exactly once.
        let later = store
            .decay_stale(NOW + 30 * DAY, 30 * DAY, 7 * DAY, 0.0)
            .expect("decay later");
        assert_eq!(later, 2);
        assert!((conf(&store) - 0.1).abs() < 1e-5, "anchor 0.8 * 0.125");
        let fresh_conf = store
            .get(&fresh_id)
            .expect("get fresh")
            .expect("fresh row")
            .confidence;
        assert!((fresh_conf - 0.4).abs() < 1e-5, "fresh anchor 0.8 * 0.5");
        let later_again = store
            .decay_stale(NOW + 30 * DAY, 30 * DAY, 7 * DAY, 0.0)
            .expect("decay later again");
        assert_eq!(later_again, 0);
        // Reinforce revalidates from the anchor: 0.8 + 0.05.
        store.reinforce(&stale_id).expect("reinforce");
        assert!(
            (conf(&store) - 0.85).abs() < 1e-6,
            "anchor-based reinforce: {}",
            conf(&store)
        );
    }

    /// Pin (empty-query/tag path): the candidate cap must apply AFTER
    /// the tag filter, so a tagged entry older than the newest 500 rows
    /// is still found.
    #[test]
    fn tag_filter_applies_before_candidate_cap() {
        let store = MemoryStore::in_memory().expect("store");
        let mut target = entry(
            MemoryKind::Fact,
            "rare tagged target",
            0.9,
            NOW - 1000 * DAY,
        );
        target.tags = vec!["target:big".to_owned()];
        let target_id = target.id.to_string();
        store.upsert(&target).expect("target");
        for i in 0..510 {
            let mut f = entry(
                MemoryKind::Fact,
                format!("filler number {i} common words").as_str(),
                0.5,
                NOW - i64::from(i) * 60,
            );
            f.tags = vec!["filler".to_owned()];
            store.upsert(&f).expect("filler");
        }
        let mut q = RecallQuery::at("", NOW);
        q.tags = vec!["target:big".to_owned()];
        let hits = store.recall_scored(&q, 10).expect("tagged recall");
        assert_eq!(hits.len(), 1, "target beyond the 500 cap must surface");
        assert_eq!(hits[0].entry.id.to_string(), target_id);
    }

    /// Crosscheck: ExpeL pool trajectories stay out of default recall,
    /// surface only with an explicit `expel:` tag filter, and insights
    /// / ordinary facts remain visible.
    #[test]
    fn pool_trajectories_excluded_from_default_recall() {
        let store = MemoryStore::in_memory().expect("store");
        let success_id =
            crate::expel::pool_add(&store, "fix-flaky", "reproduced race then fixed", true)
                .expect("pool success");
        let failure_id = crate::expel::pool_add(
            &store,
            "fix-flaky",
            "patched blindly without reproducing",
            false,
        )
        .expect("pool failure");
        let insight_id = crate::expel::apply_insight_op(
            &store,
            None,
            crate::expel::InsightOp::Add {
                text: "always reproduce races first".to_owned(),
            },
        )
        .expect("insight add")
        .expect("insight id");
        let fact = entry(MemoryKind::Fact, "ordinary kitchen fact", 0.9, NOW);
        let fact_id = fact.id.to_string();
        store.upsert(&fact).expect("fact");

        let default_q = RecallQuery::at("", NOW);
        let default_hits = store
            .recall_scored(&default_q, 100)
            .expect("default recall");
        let default_ids: Vec<String> = default_hits
            .iter()
            .map(|h| h.entry.id.to_string())
            .collect();
        assert!(
            !default_ids.contains(&success_id),
            "pool success hidden: {default_ids:?}"
        );
        assert!(!default_ids.contains(&failure_id), "pool failure hidden");
        assert!(default_ids.contains(&insight_id), "insight stays visible");
        assert!(
            default_ids.contains(&fact_id),
            "ordinary fact stays visible"
        );
        // Text path too: pool text terms must not surface by default.
        let text_hits = store.recall("reproduced race", 10).expect("text recall");
        assert!(
            !text_hits.iter().any(|h| h.id.to_string() == success_id),
            "pool hidden on text path: {text_hits:?}"
        );

        let mut tagged = RecallQuery::at("", NOW);
        tagged.tags = vec!["expel:success".to_owned()];
        let tagged_hits = store
            .recall_scored(&tagged, 10)
            .expect("expel-tagged recall");
        assert!(
            tagged_hits
                .iter()
                .any(|h| h.entry.id.to_string() == success_id),
            "pool visible with explicit expel: filter"
        );
        assert!(
            !tagged_hits
                .iter()
                .any(|h| h.entry.id.to_string() == failure_id),
            "any-of tag filter still applies"
        );
        let mut task_q = RecallQuery::at("reproduced", NOW);
        task_q.tags = vec!["expel:fix-flaky".to_owned()];
        let task_hits = store.recall_scored(&task_q, 10).expect("task recall");
        assert!(
            task_hits
                .iter()
                .any(|h| h.entry.id.to_string() == success_id),
            "pool visible via expel:<task> filter: {task_hits:?}"
        );
    }

    #[test]
    fn open_persists_to_cortexdb_and_reopens_cleanly() {
        let dir = std::env::temp_dir().join(format!("pc-pcmem01-open-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("memory.db");
        {
            let store = MemoryStore::open(&path).expect("open");
            store
                .upsert(&entry(MemoryKind::Fact, "header check fact", 0.9, NOW))
                .expect("upsert");
            let cdb = std::path::PathBuf::from(format!("{}.cdb", path.display()));
            assert!(cdb.is_dir(), "cortexdb dir created next to legacy path");
            assert!(!path.exists(), "no PCMEM01 file is written any more");
        }
        {
            let store = MemoryStore::open(&path).expect("reopen");
            assert_eq!(store.len().expect("len"), 1);
            assert_eq!(store.recall("header", 5).expect("recall").len(), 1);
        }
        // `:memory:` stays ephemeral and never writes a file.
        let mem = MemoryStore::in_memory().expect("in_memory");
        assert!(mem.is_empty().expect("empty"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod graph_recall_tests {
    use super::super::*;
    use crate::graph::RelationKind;
    use crate::rank::RecallQuery;
    use primecortex_types::{MemoryEntry, MemoryKind};

    const NOW: i64 = 1_700_000_000;
    const DAY: i64 = 24 * 3600;

    fn filler_store() -> MemoryStore {
        let store = MemoryStore::in_memory().expect("store");
        for i in 0..20 {
            let mut f = MemoryEntry::new(
                MemoryKind::Fact,
                format!("filler doc {i} gardening cooking travel music"),
            );
            f.confidence = 0.5;
            f.last_used_at = NOW;
            store.upsert(&f).expect("filler");
        }
        store
    }

    fn entry(kind: MemoryKind, text: &str, conf: f32, used: i64) -> MemoryEntry {
        let mut e = MemoryEntry::new(kind, text);
        e.confidence = conf;
        e.created_at = used - 10 * DAY;
        e.last_used_at = used;
        e
    }

    fn graph_entry(text: &str, conf: f32, used: i64, tags: &[&str]) -> MemoryEntry {
        let mut e = MemoryEntry::new(MemoryKind::Fact, text);
        e.confidence = conf;
        e.created_at = used - 10 * DAY;
        e.last_used_at = used;
        e.tags = tags.iter().map(|t| (*t).to_owned()).collect();
        e
    }

    #[test]
    fn edge_recall_lifts_neighbour_and_tag_filter_still_applies() {
        let store = MemoryStore::in_memory().expect("store");
        let seed = graph_entry("database migration rollback plan", 0.9, NOW, &[]);
        let neighbour = graph_entry("rollback runbook checklist", 0.9, NOW, &[]);
        let blocked = graph_entry("rollback secret notes", 0.9, NOW, &["other"]);
        for e in [&seed, &neighbour, &blocked] {
            store.upsert(e).expect("upsert");
        }
        store
            .add_relation(
                &seed.id.to_string(),
                RelationKind::Supports,
                &neighbour.id.to_string(),
                0.9,
            )
            .expect("edge neighbour");
        store
            .add_relation(
                &seed.id.to_string(),
                RelationKind::Supports,
                &blocked.id.to_string(),
                0.9,
            )
            .expect("edge blocked");

        // Baseline (graph disabled): neighbour may still match a query
        // term textually via OR; assert the graph term explicitly
        // instead of absence.
        let mut off = RecallQuery::at("database migration rollback", NOW);
        off.weights.graph = 0.0;
        let base = store.recall_scored(&off, 10).expect("base recall");
        let base_neighbour = base.iter().find(|h| h.entry.id == neighbour.id);
        if let Some(hit) = base_neighbour {
            assert_eq!(hit.score.graph, 0.0, "graph off => no graph term");
        }

        let query = RecallQuery::at("database migration rollback", NOW);
        let hits = store.recall_scored(&query, 10).expect("graph recall");
        let lifted = hits
            .iter()
            .find(|h| h.entry.id == neighbour.id)
            .expect("1-hop neighbour must surface via edge");
        assert!(lifted.score.graph > 0.0, "graph bonus: {:?}", lifted.score);
        assert!(lifted.score.total > 0.0);

        // Tag filter still applies to expanded neighbours.
        let mut tagged = RecallQuery::at("database migration rollback", NOW);
        tagged.tags = vec!["missing-tag".to_owned()];
        let filtered = store.recall_scored(&tagged, 10).expect("tagged recall");
        assert!(
            filtered.is_empty(),
            "tag filter must exclude neighbours: {filtered:?}"
        );
    }

    #[test]
    fn contradiction_decay_lowers_older_entry_only() {
        let store = MemoryStore::in_memory().expect("store");
        let older = graph_entry("deploy uses blue green strategy", 0.9, NOW - 10 * DAY, &[]);
        let newer = graph_entry("deploy never uses blue green strategy", 0.9, NOW, &[]);
        // Same tokens minus the negator => opposite polarity, >=2 shared.
        store.upsert(&older).expect("older");
        store.upsert(&newer).expect("newer");

        let query = RecallQuery::at("deploy blue green", NOW);
        let hits = store.recall_scored(&query, 10).expect("recall");
        let old_hit = hits
            .iter()
            .find(|h| h.entry.id == older.id)
            .expect("older hit");
        let new_hit = hits
            .iter()
            .find(|h| h.entry.id == newer.id)
            .expect("newer hit");
        assert!(
            old_hit.score.confidence < 0.9,
            "older confidence must decay: {}",
            old_hit.score.confidence
        );
        assert_eq!(
            new_hit.score.confidence, 0.9,
            "newer entry is not decayed by the older one"
        );
        // Stored rows are untouched (decay is a ranking-time effect).
        let stored_old = store.get(&older.id.to_string()).expect("get").expect("row");
        assert_eq!(stored_old.confidence, 0.9);
    }

    #[test]
    fn without_edges_or_contradiction_ranking_is_bit_stable() {
        let store = filler_store();
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration rollback plan",
                0.9,
                NOW,
            ))
            .expect("a");
        store
            .upsert(&entry(MemoryKind::Fact, "database", 0.9, NOW))
            .expect("b");
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration rollback notes",
                0.1,
                NOW - 180 * DAY,
            ))
            .expect("c");
        let mut off = RecallQuery::at("database migration rollback", NOW);
        off.weights.graph = 0.0;
        let baseline = store.recall_scored(&off, 3).expect("baseline");
        let on = RecallQuery::at("database migration rollback", NOW);
        let with_graph = store.recall_scored(&on, 3).expect("with graph default");
        assert_eq!(baseline.len(), with_graph.len());
        for (a, b) in baseline.iter().zip(with_graph.iter()) {
            assert_eq!(a.entry.id, b.entry.id);
            assert_eq!(
                a.score.total.to_bits(),
                b.score.total.to_bits(),
                "bit-stable totals"
            );
            assert_eq!(a.score.graph, 0.0);
            assert_eq!(b.score.graph, 0.0);
        }
    }

    #[test]
    fn polarity_heuristic_detects_negation() {
        assert_eq!(
            crate::rank::text_polarity("always deploy on friday"),
            Some(true)
        );
        assert_eq!(
            crate::rank::text_polarity("never deploy on friday"),
            Some(false)
        );
        assert_eq!(
            crate::rank::text_polarity("niemals freitags deployen"),
            Some(false)
        );
        assert!(crate::rank::texts_contradict(
            "deploy uses blue green strategy",
            "deploy never uses blue green strategy"
        ));
        assert!(!crate::rank::texts_contradict(
            "deploy uses blue green strategy",
            "deploy uses rolling strategy"
        ));
    }
}

#[cfg(test)]
mod v2_tests {
    use super::super::state::{FILE_HEADER, MemoryDbState, StoredMemoryEntry};
    use super::super::*;
    use crate::graph::RelationKind;
    use crate::rank::{FusionMode, RecallQuery};
    use primecortex_types::{MemoryEntry, MemoryKind};
    use std::path::Path;

    const NOW: i64 = 1_700_000_000;
    const DAY: i64 = 24 * 3600;

    fn entry(kind: MemoryKind, text: &str, conf: f32, used: i64) -> MemoryEntry {
        let mut e = MemoryEntry::new(kind, text);
        e.confidence = conf;
        e.created_at = used - 10 * DAY;
        e.last_used_at = used;
        e
    }

    fn timed(text: &str, created: i64) -> MemoryEntry {
        let mut e = entry(MemoryKind::Fact, text, 0.9, created);
        e.created_at = created;
        e.last_used_at = created;
        e
    }

    fn ids(entries: &[MemoryEntry]) -> Vec<String> {
        entries.iter().map(|e| e.id.to_string()).collect()
    }

    fn write_state_file(path: &Path, state: &MemoryDbState) {
        let mut bytes = FILE_HEADER.to_vec();
        bytes.extend_from_slice(&serde_json::to_vec(state).expect("serialize state"));
        std::fs::write(path, bytes).expect("write state file");
    }

    #[test]
    fn legacy_sqlite_file_fails_closed_with_backup() {
        // E4: no SQLite importer; open fails closed naming the
        // backup, original left byte-identical in place (never
        // a silent fresh start). Moving it aside opens fresh.
        let dir = std::env::temp_dir().join(format!("pc-legacy-backup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("memory.db");
        let mut legacy = b"SQLite format 3\0".to_vec();
        legacy.extend_from_slice(b" ... rest of an old-format file ...");
        std::fs::write(&path, &legacy).expect("write legacy file");
        let err = match MemoryStore::open(&path) {
            Ok(_) => panic!("sqlite legacy must fail closed"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("not imported"), "{err}");
        let bak = std::path::PathBuf::from(format!("{}.pre-cortexdb.bak", path.display()));
        assert!(bak.exists(), "legacy bytes preserved at {}", bak.display());
        assert_eq!(std::fs::read(&bak).expect("read bak"), legacy);
        assert_eq!(
            std::fs::read(&path).expect("read legacy"),
            legacy,
            "original untouched on fail-closed"
        );
        std::fs::remove_file(&path).expect("move aside");
        let store = MemoryStore::open(&path).expect("fresh open after moving aside");
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "fresh fact after backup",
                0.9,
                NOW,
            ))
            .expect("upsert");
        drop(store);
        let store = MemoryStore::open(&path).expect("reopen");
        assert_eq!(store.len().expect("len"), 1);
        assert_eq!(store.recall("fresh", 5).expect("recall").len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn as_of_recall_filters_both_temporal_axes() {
        let store = MemoryStore::in_memory().expect("store");
        let mut past = timed("temporal past fact", NOW - 20 * DAY);
        past.valid_from = Some(NOW - 10 * DAY);
        past.valid_until = Some(NOW + 10 * DAY);
        let mut future = timed("temporal future fact", NOW - 20 * DAY);
        future.valid_from = Some(NOW + 10 * DAY);
        let mut expired = timed("temporal expired fact", NOW - 20 * DAY);
        expired.expired_at = Some(NOW - 5 * DAY);
        for e in [&past, &future, &expired] {
            store.upsert(e).expect("upsert");
        }
        let (past_id, future_id, expired_id) = (
            past.id.to_string(),
            future.id.to_string(),
            expired.id.to_string(),
        );
        // At NOW: past valid, future not yet valid, expired already closed.
        let now_ids = ids(&store.recall_as_of("temporal", 10, NOW).expect("as_of now"));
        assert!(now_ids.contains(&past_id), "{now_ids:?}");
        assert!(!now_ids.contains(&future_id), "{now_ids:?}");
        assert!(!now_ids.contains(&expired_id), "{now_ids:?}");
        // In the past (before past.valid_from, before future.valid_from,
        // after expired.created): only the then-current row shows.
        let then_ids = ids(&store
            .recall_as_of("temporal", 10, NOW - 15 * DAY)
            .expect("as_of past"));
        assert!(then_ids.contains(&expired_id), "{then_ids:?}");
        assert!(!then_ids.contains(&past_id), "{then_ids:?}");
        assert!(!then_ids.contains(&future_id), "{then_ids:?}");
        // After past.valid_until it drops out; future has begun.
        let later_ids = ids(&store
            .recall_as_of("temporal", 10, NOW + 20 * DAY)
            .expect("as_of later"));
        assert!(later_ids.contains(&future_id), "{later_ids:?}");
        assert!(!later_ids.contains(&past_id), "{later_ids:?}");
        // Plain recall() is the unfiltered current view: all three.
        let current_ids = ids(&store.recall("temporal", 10).expect("recall"));
        assert!(current_ids.contains(&past_id), "{current_ids:?}");
        assert!(current_ids.contains(&future_id), "{current_ids:?}");
        assert!(current_ids.contains(&expired_id), "{current_ids:?}");
    }

    #[test]
    fn supersession_closes_intervals_and_supersedes_links_hook() {
        let store = MemoryStore::in_memory().expect("store");
        let old = timed("version one statement", NOW - 30 * DAY);
        let mut new = timed("version two statement", NOW - DAY);
        new.valid_from = Some(NOW - DAY);
        store.upsert(&old).expect("old");
        store.upsert(&new).expect("new");
        store
            .apply_supersession(&new.id.to_string(), &old.id.to_string())
            .expect("supersede");
        let closed = store
            .get(&old.id.to_string())
            .expect("get")
            .expect("old row kept");
        assert_eq!(
            closed.valid_until,
            Some(NOW - DAY),
            "valid_until = new.valid_from"
        );
        assert!(
            closed.expired_at.is_some(),
            "expired_at = recording instant"
        );
        // Before the boundary the old fact was the visible one...
        let before = ids(&store
            .recall_as_of("version", 10, NOW - 2 * DAY)
            .expect("as_of before"));
        assert!(before.contains(&old.id.to_string()), "{before:?}");
        assert!(!before.contains(&new.id.to_string()), "{before:?}");
        // ...at NOW the new fact holds and the old interval is closed.
        let now_ids = ids(&store.recall_as_of("version", 10, NOW).expect("as_of now"));
        assert!(now_ids.contains(&new.id.to_string()), "{now_ids:?}");
        assert!(!now_ids.contains(&old.id.to_string()), "{now_ids:?}");

        // Fallback: no valid_from on the new row -> its created_at bounds.
        let old2 = timed("channel note one", NOW - 30 * DAY);
        let new2 = timed("channel note two", NOW - 3 * DAY);
        store.upsert(&old2).expect("old2");
        store.upsert(&new2).expect("new2");
        store
            .add_relation(
                &new2.id.to_string(),
                RelationKind::Supersedes,
                &old2.id.to_string(),
                1.0,
            )
            .expect("supersedes edge");
        let closed2 = store.get(&old2.id.to_string()).expect("get").expect("row");
        assert_eq!(
            closed2.valid_until,
            Some(NOW - 3 * DAY),
            "created_at fallback"
        );
        assert!(closed2.expired_at.is_some());

        // Self-supersession and unknown ids are rejected.
        assert!(
            store
                .apply_supersession(&new.id.to_string(), &new.id.to_string())
                .is_err()
        );
        assert!(
            store
                .apply_supersession("00000000-0000-0000-0000-000000000099", &old.id.to_string())
                .is_err()
        );
        assert!(
            store
                .apply_supersession(&new.id.to_string(), "00000000-0000-0000-0000-000000000099")
                .is_err()
        );
    }

    #[test]
    fn entity_boost_lifts_match_only_with_positive_weight_and_floor() {
        let store = MemoryStore::in_memory().expect("store");
        let mut a = entry(MemoryKind::Fact, "deploy Alpha server", 0.9, NOW);
        a.tags = vec!["entity:Alpha".into()];
        let mut b = entry(MemoryKind::Fact, "deploy Beta server", 0.9, NOW);
        b.tags = vec!["entity:Beta".into()];
        // Matches the entity tag but neither query term: no text floor,
        // so it must never be lifted into the results by the boost.
        let mut c = entry(MemoryKind::Fact, "unrelated gamma notes", 0.9, NOW);
        c.tags = vec!["entity:Alpha".into()];
        for e in [&a, &b, &c] {
            store.upsert(e).expect("upsert");
        }
        let mut off = RecallQuery::at("deploy Alpha server", NOW);
        off.weights.graph = 0.0;
        off.weights.entity = 0.0;
        off.weights.utility = 0.0;
        let base = store.recall_scored(&off, 10).expect("base recall");
        let base_a = base.iter().find(|h| h.entry.id == a.id).expect("a present");
        assert_eq!(base_a.score.entity, 0.0, "zero weight: no entity term");
        assert!(
            !base.iter().any(|h| h.entry.id == c.id),
            "c has no text floor"
        );

        let mut on = RecallQuery::at("deploy Alpha server", NOW);
        on.weights.graph = 0.0;
        on.weights.utility = 0.0;
        on.weights.entity = 0.5;
        let boosted = store.recall_scored(&on, 10).expect("boosted recall");
        let hit_a = boosted
            .iter()
            .find(|h| h.entry.id == a.id)
            .expect("a present");
        let hit_b = boosted
            .iter()
            .find(|h| h.entry.id == b.id)
            .expect("b present");
        // Alpha link weight 1.0 (only entity, first in text), n_linked 1
        // => boost = 1.0 * 0.5 / 1 = 0.5; Beta entry matches no query entity.
        assert!((hit_a.score.entity - 0.5).abs() < 1e-6, "{:?}", hit_a.score);
        assert_eq!(hit_b.score.entity, 0.0);
        assert!(
            hit_a.score.total > base_a.score.total,
            "boost lifts the match"
        );
        assert!(
            !boosted.iter().any(|h| h.entry.id == c.id),
            "entity boost must not surface floor-less entries"
        );
    }

    #[test]
    fn utility_blend_and_record_memory_outcome() {
        let store = MemoryStore::in_memory().expect("store");
        let mut x = entry(MemoryKind::Fact, "utility alpha report", 0.9, NOW);
        x.q_utility = Some(1.0);
        let mut y = entry(MemoryKind::Fact, "utility beta report", 0.9, NOW);
        y.q_utility = Some(0.0);
        store.upsert(&x).expect("x");
        store.upsert(&y).expect("y");

        // Zero utility weight: learned Q must not move the total.
        let mut off = RecallQuery::at("utility report", NOW);
        off.weights.graph = 0.0;
        off.weights.utility = 0.0;
        off.weights.entity = 0.0;
        let base = store.recall_scored(&off, 10).expect("base");
        let bx = base.iter().find(|h| h.entry.id == x.id).expect("x");
        let by = base.iter().find(|h| h.entry.id == y.id).expect("y");
        assert!(
            (bx.score.total - by.score.total).abs() < 1e-6,
            "symmetric fixtures"
        );

        let mut on = RecallQuery::at("utility report", NOW);
        // Isolate the utility term (other weights 0) so the blend is
        // visible without the [0, 1] total clamp eating it.
        on.weights = crate::rank::RankWeights {
            text: 0.0,
            recency: 0.0,
            confidence: 0.0,
            tag: 0.0,
            vector: 0.0,
            graph: 0.0,
            entity: 0.0,
            utility: 0.5,
            fusion: FusionMode::WeightedSum,
            sigmoid_bm25: false,
        };
        let blended = store.recall_scored(&on, 10).expect("blended");
        let hx = blended.iter().find(|h| h.entry.id == x.id).expect("x");
        let hy = blended.iter().find(|h| h.entry.id == y.id).expect("y");
        assert_eq!(hx.score.utility, 1.0);
        assert_eq!(hy.score.utility, 0.0);
        assert!(hx.score.total > hy.score.total + 0.4, "Q blends anteilig");

        // Outcome learning: Q <- Q + 0.1 * (r - Q) from neutral 0.5.
        let mut z = entry(MemoryKind::Fact, "outcome learning entry", 0.5, NOW);
        z.q_utility = None;
        let zid = z.id.to_string();
        store.upsert(&z).expect("z");
        store.record_memory_outcome(&zid, 1.0).expect("reward");
        let after = store.get(&zid).expect("get").expect("row");
        assert!((after.q_utility.expect("q") - 0.55).abs() < 1e-6);
        store.record_memory_outcome(&zid, 0.0).expect("penalty");
        let after2 = store.get(&zid).expect("get").expect("row");
        assert!((after2.q_utility.expect("q") - 0.495).abs() < 1e-6);
        assert!(
            store
                .record_memory_outcome("00000000-0000-0000-0000-000000000099", 1.0)
                .is_err()
        );
    }

    #[test]
    fn v2_fields_persist_through_upsert_and_recall() {
        let store = MemoryStore::in_memory().expect("store");
        let mut e = entry(MemoryKind::Fact, "provenance check entry", 0.9, NOW);
        e.valid_from = Some(NOW - DAY);
        e.valid_until = Some(NOW + DAY);
        e.source_text = Some("verbatim snippet from the transcript".into());
        e.state_key = Some("project:provenance".into());
        e.q_utility = Some(0.8);
        store.upsert(&e).expect("upsert");
        let got = store.get(&e.id.to_string()).expect("get").expect("row");
        assert_eq!(got.valid_from, Some(NOW - DAY));
        assert_eq!(got.valid_until, Some(NOW + DAY));
        assert_eq!(got.expired_at, None);
        assert_eq!(
            got.source_text.as_deref(),
            Some("verbatim snippet from the transcript")
        );
        assert_eq!(got.state_key.as_deref(), Some("project:provenance"));
        assert_eq!(got.q_utility, Some(0.8));
        let hits = store.recall("provenance", 5).expect("recall");
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].source_text, got.source_text,
            "recall carries source_text"
        );
    }

    #[test]
    fn rrf_fusion_reranks_candidates_when_enabled() {
        let store = MemoryStore::in_memory().expect("store");
        store
            .upsert(&entry(MemoryKind::Fact, "fusion alpha strong", 0.9, NOW))
            .expect("a");
        store
            .upsert(&entry(MemoryKind::Fact, "fusion beta", 0.9, NOW))
            .expect("b");
        let mut weighted = RecallQuery::at("fusion alpha strong", NOW);
        weighted.weights.graph = 0.0;
        let base = store.recall_scored(&weighted, 10).expect("weighted");
        assert_eq!(base.len(), 2);
        let mut fused_q = RecallQuery::at("fusion alpha strong", NOW);
        fused_q.weights.graph = 0.0;
        fused_q.weights.fusion = FusionMode::Rrf;
        let fused = store.recall_scored(&fused_q, 10).expect("rrf");
        assert_eq!(fused.len(), 2);
        // Normalised RRF totals: best fused candidate = 1.0 exactly.
        assert!(
            (fused[0].score.total - 1.0).abs() < 1e-6,
            "{:?}",
            fused[0].score
        );
        assert!(fused[0].score.total > fused[1].score.total);
        // The strong text+total winner stays first under fusion too.
        assert_eq!(fused[0].entry.text, "fusion alpha strong");
    }

    /// Pin (as-of path): an entry valid at `as_of` but outside the
    /// newest 500 rows must still be found — the as-of predicate runs
    /// before the candidate cap.
    #[test]
    fn as_of_recall_finds_entry_beyond_candidate_cap() {
        let store = MemoryStore::in_memory().expect("store");
        let target = timed("ancient valid fact", NOW - 1000 * DAY);
        let target_id = target.id.to_string();
        store.upsert(&target).expect("target");
        for i in 0..510 {
            let f = timed(
                &format!("fresh filler {i}"),
                NOW - 10 * DAY + i64::from(i) * 60,
            );
            store.upsert(&f).expect("filler");
        }
        // At NOW-500d the fillers did not exist yet (created later);
        // the target was valid. Taking the 500 newest rows first and
        // filtering them all away would return 0 hits.
        let hits = store
            .recall_as_of("", 10, NOW - 500 * DAY)
            .expect("as_of recall");
        assert_eq!(hits.len(), 1, "only the then-valid target: {hits:?}");
        assert_eq!(hits[0].id.to_string(), target_id);
        let text_hits = store
            .recall_as_of("ancient", 10, NOW - 500 * DAY)
            .expect("as_of text recall");
        assert!(
            text_hits.iter().any(|h| h.id.to_string() == target_id),
            "text as-of finds the target too"
        );
    }

    /// Pin: a legacy state file whose rows carry `entity:` tags but no
    /// entity links gets its links backfilled on open, and the boost
    /// fires through recall immediately.
    #[test]
    fn entity_links_backfilled_on_open_for_legacy_state() {
        let dir = std::env::temp_dir().join(format!("pc-entity-backfill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("memory.db");
        let mut e = entry(MemoryKind::Fact, "deploy Alpha server", 0.9, NOW);
        e.created_at = 1000;
        e.last_used_at = 2000;
        e.tags = vec!["entity:Alpha".into()];
        let id = e.id.to_string();
        let mut state = MemoryDbState {
            next_seq: 1,
            ..Default::default()
        };
        state.entries.insert(
            id.clone(),
            StoredMemoryEntry {
                entry: e,
                normalized_text: String::new(),
                confidence_anchor: Some(0.9),
                seq: 0,
            },
        );
        // `entity_links` intentionally left empty (legacy file).
        write_state_file(&path, &state);

        let store = MemoryStore::open(&path).expect("open migrates");
        {
            let rows = store
                .db_handle()
                .index_scan("entity_links", "entry", id.as_bytes())
                .expect("link scan");
            let link = rows
                .iter()
                .filter_map(|(_, b)| {
                    serde_json::from_slice::<super::super::state::StoredEntityLink>(b).ok()
                })
                .find(|l| l.entity_tag == "entity:alpha" && l.entry_id == id)
                .expect("entity link backfilled for legacy row");
            assert!(
                (link.weight() - 1.0).abs() < 1e-9,
                "primary entity weight: {}",
                link.weight()
            );
        }
        // And the boost actually fires through recall now.
        let q = RecallQuery::at("deploy Alpha server", 3000);
        let hits = store.recall_scored(&q, 5).expect("recall");
        let hit = hits
            .iter()
            .find(|h| h.entry.id.to_string() == id)
            .expect("legacy row recalled");
        assert!(hit.score.entity > 0.0, "entity boost live: {:?}", hit.score);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Reopen + same-id replace: the new text matches, the old text is
    /// gone (no ghost index rows can exist — text search derives from
    /// the stored text itself).
    #[test]
    fn reopen_then_same_id_replace_leaves_no_ghost_terms() {
        let dir = std::env::temp_dir().join(format!("pc-reopen-replace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("memory.db");
        let id = {
            let store = MemoryStore::open(&path).expect("open");
            let e = entry(MemoryKind::Fact, "alpha original wording", 0.9, NOW);
            store.upsert(&e).expect("upsert");
            e.id.to_string()
        };
        let store = MemoryStore::open(&path).expect("reopen");
        let mut e = store.get(&id).expect("get").expect("row");
        e.text = "beta replaced wording".to_owned();
        store.upsert(&e).expect("same-id replace after reopen");
        assert_eq!(store.recall("beta", 5).expect("beta").len(), 1);
        assert!(store.recall("alpha", 5).expect("alpha gone").is_empty());
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A corrupt `PCMEM01` payload surfaces from `open` as a parse
    /// error naming the reason, and the failed open leaves the file
    /// untouched (retryable, never silently rewritten).
    #[test]
    fn corrupt_file_errors_on_open_and_is_left_untouched() {
        let dir = std::env::temp_dir().join(format!("pc-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("memory.db");
        let mut bytes = FILE_HEADER.to_vec();
        bytes.extend_from_slice(b"{not json");
        std::fs::write(&path, &bytes).expect("write corrupt file");
        match MemoryStore::open(&path) {
            Ok(_) => panic!("corrupt file must error, not silently start clean"),
            Err(e) => {
                let msg = e.to_string();
                assert!(msg.contains("parse"), "error must name the reason: {msg}");
                assert!(
                    msg.contains("backup preserved at"),
                    "error must name the backup: {msg}"
                );
            }
        }
        assert_eq!(
            std::fs::read(&path).expect("read back"),
            bytes,
            "failed open leaves the file untouched"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod migration_tests {
    use super::super::state::{MemoryDbState, StoredMemoryEntry, StoredRelation};
    use super::super::*;
    use crate::lessons::{Lesson, LessonProvenance};
    use primecortex_types::{MemoryEntry, MemoryKind};
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    const NOW: i64 = 1_700_000_000;
    const DAY: i64 = 24 * 3600;

    fn ent(text: &str, conf: f32, used: i64) -> MemoryEntry {
        let mut e = MemoryEntry::new(MemoryKind::Fact, text);
        e.confidence = conf;
        e.created_at = used - 10 * DAY;
        e.last_used_at = used;
        e
    }

    fn temp_path(tag: &str) -> std::path::PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "pc-mem-{tag}-{}-{n}-{}.db",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ))
    }

    fn fixture() -> (Vec<u8>, String, String, String) {
        let now = chrono::Utc::now().timestamp();
        let mut e1 = ent("database migration rollback plan", 0.9, NOW);
        e1.tags = vec!["entity:Alpha".to_owned()];
        let e2 = ent("database", 0.9, NOW);
        let e3 = ent("database migration rollback notes", 0.1, NOW - 180 * DAY);
        let (id1, id2, id3) = (e1.id.to_string(), e2.id.to_string(), e3.id.to_string());
        let mut entries = BTreeMap::new();
        for (seq, e) in [(0u64, &e1), (1, &e2), (2, &e3)] {
            entries.insert(
                e.id.to_string(),
                StoredMemoryEntry {
                    entry: e.clone(),
                    normalized_text: String::new(),
                    confidence_anchor: Some(e.confidence),
                    seq,
                },
            );
        }
        for i in 0..5 {
            let f = ent(&format!("filler doc {i} gardening cooking"), 0.5, NOW);
            entries.insert(
                f.id.to_string(),
                StoredMemoryEntry {
                    entry: f,
                    normalized_text: String::new(),
                    confidence_anchor: Some(0.5),
                    seq: 3 + i,
                },
            );
        }
        let mut fresh = Lesson::new(
            "fresh migrated lesson",
            LessonProvenance::verified("t1", "s1", now),
        );
        fresh.id = "lesson-fresh".to_owned();
        let mut stale = Lesson::new(
            "stale migrated lesson",
            LessonProvenance::verified("t2", "s2", now - 200 * DAY),
        );
        stale.id = "lesson-stale".to_owned();
        stale.last_used_at = now - 200 * DAY;
        let state = MemoryDbState {
            next_seq: 8,
            entries,
            relations: vec![StoredRelation::from_parts(&id1, "supports", &id2, 0.8)],
            entity_links: Vec::new(),
            lessons: [
                ("lesson-fresh".to_owned(), fresh),
                ("lesson-stale".to_owned(), stale),
            ]
            .into_iter()
            .collect(),
        };
        let mut bytes = b"PCMEM01\n".to_vec();
        bytes.extend_from_slice(&serde_json::to_vec(&state).expect("fixture"));
        (bytes, id1, id2, id3)
    }

    #[test]
    fn legacy_pcmem01_migrates_with_parity_and_ttl_prune() {
        let path = temp_path("parity");
        let (bytes, id1, id2, id3) = fixture();
        std::fs::write(&path, &bytes).expect("write fixture");
        {
            let store = MemoryStore::open(&path).expect("migrating open");
            assert_eq!(store.len().expect("len"), 8);
            let got = store.get(&id1).expect("get").expect("row");
            assert_eq!(got.text, "database migration rollback plan");
            // Seeded recall parity: strong fresh hit first, stale last.
            let q = crate::rank::RecallQuery::at("database migration rollback", NOW);
            let hits = store.recall_scored(&q, 3).expect("recall");
            let got_ids: Vec<String> = hits.iter().map(|h| h.entry.id.to_string()).collect();
            assert_eq!(got_ids, vec![id1.clone(), id2.clone(), id3.clone()]);
            // Relations migrated + indexed reads.
            let rels = store.relations_of(&id1).expect("relations_of");
            assert_eq!(rels.len(), 1);
            assert_eq!(rels[0].target_id, id2);
            assert_eq!(store.relations_to(&id2).expect("to").len(), 1);
            assert_eq!(
                store
                    .relations_by_kind(crate::graph::RelationKind::Supports)
                    .expect("by_kind")
                    .len(),
                1
            );
            // Entity link backfilled by migration healing.
            let rows = store
                .db_handle()
                .index_scan("entity_links", "entry", id1.as_bytes())
                .expect("link scan");
            assert_eq!(rows.len(), 1, "entity link healed on migration");
            // TTL prune on open: stale lesson gone, fresh survives.
            assert!(store.get_lesson("lesson-stale").expect("stale").is_none());
            assert!(store.get_lesson("lesson-fresh").expect("fresh").is_some());
            // Seq counter resumes past migrated rows.
            let fresh_entry = ent("post migration entry", 0.5, NOW);
            store.upsert(&fresh_entry).expect("upsert after migration");
            assert_eq!(store.len().expect("len"), 9);
        }
        assert!(!path.exists(), "legacy path freed by rename");
        let bak = std::path::PathBuf::from(format!("{}.pre-cortexdb.bak", path.display()));
        assert_eq!(std::fs::read(&bak).expect("bak"), bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&bak)
                .expect("bak meta")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "backup must be created 0600");
        }
        let store = MemoryStore::open(&path).expect("second open");
        assert_eq!(store.len().expect("len"), 9);
        assert!(store.get_lesson("lesson-stale").expect("stale").is_none());
        drop(store);
        let _ = std::fs::remove_file(&bak);
        let _ = std::fs::remove_dir_all(format!("{}.cdb", path.display()));
    }

    #[test]
    fn garbage_legacy_fails_closed_with_backup() {
        let path = temp_path("garbage");
        let bytes = b"not a memory db at all";
        std::fs::write(&path, bytes).expect("write");
        assert!(MemoryStore::open(&path).is_err());
        assert_eq!(std::fs::read(&path).expect("read"), bytes.to_vec());
        let bak = std::path::PathBuf::from(format!("{}.pre-cortexdb.bak", path.display()));
        assert_eq!(std::fs::read(&bak).expect("bak"), bytes.to_vec());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&bak);
        let _ = std::fs::remove_dir_all(format!("{}.cdb", path.display()));
    }

    struct FailAfterMarker(Arc<AtomicBool>);
    impl primecortex_db::IoHook for FailAfterMarker {
        fn on_write(
            &self,
            _segment: &std::path::Path,
            _offset: u64,
            data: &[u8],
        ) -> Option<std::io::Result<()>> {
            if self.0.load(Ordering::SeqCst) {
                return Some(Err(std::io::Error::other("injected failure")));
            }
            if data.windows(7).any(|w| w == b"copying") {
                self.0.store(true, Ordering::SeqCst);
            }
            None
        }
    }

    #[test]
    fn migration_resumes_after_mid_copy_failure() {
        let path = temp_path("resume");
        let (bytes, id1, _, _) = fixture();
        std::fs::write(&path, &bytes).expect("write fixture");
        let armed = Arc::new(AtomicBool::new(false));
        let options =
            primecortex_db::Options::default().io_hook(Arc::new(FailAfterMarker(armed.clone())));
        assert!(
            MemoryStore::open_with_options(&path, options).is_err(),
            "injected mid-copy failure must surface"
        );
        assert_eq!(std::fs::read(&path).expect("legacy present"), bytes);
        let store = MemoryStore::open(&path).expect("resuming open");
        assert_eq!(store.len().expect("len"), 8);
        assert!(store.get(&id1).expect("get").is_some());
        assert!(!path.exists(), "legacy renamed after verify");
        drop(store);
        for suffix in ["", ".1"] {
            let candidate =
                std::path::PathBuf::from(format!("{}.pre-cortexdb.bak{suffix}", path.display()));
            let _ = std::fs::remove_file(candidate);
        }
        let _ = std::fs::remove_dir_all(format!("{}.cdb", path.display()));
    }

    #[test]
    fn fts_folding_recall_matches_diacritics_and_cjk() {
        let store = MemoryStore::in_memory().expect("store");
        store
            .upsert(&ent("Schon lauft die Strasse nach Munchen", 0.9, NOW))
            .expect("upsert folded");
        // Query with diacritics/ß folds to the stored ascii tokens.
        let hits = store.recall("schon strasse", 5).expect("folded recall");
        assert_eq!(hits.len(), 1, "{hits:?}");
        store
            .upsert(&ent(
                "\u{6771}\u{4eac}\u{90fd}\u{306e}\u{5929}\u{6c17}",
                0.9,
                NOW,
            ))
            .expect("upsert cjk");
        // CJK bigram query: two-char subsequence of the stored run.
        let hits = store.recall("\u{4eac}\u{90fd}", 5).expect("cjk recall");
        assert_eq!(hits.len(), 1, "{hits:?}");
    }

    #[test]
    fn two_handles_two_threads_lose_nothing() {
        let path = temp_path("mp-threads");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        let h1 = Arc::new(MemoryStore::open(&path).expect("h1"));
        let h2 = Arc::new(MemoryStore::open(&path).expect("h2"));
        let (s1, s2) = (h1.clone(), h2.clone());
        std::thread::scope(|scope| {
            let t1 = scope.spawn(move || {
                for i in 0..20 {
                    s1.upsert(&ent(&format!("thread one unique {i}"), 0.5, NOW))
                        .expect("upsert1");
                }
            });
            let t2 = scope.spawn(move || {
                for i in 0..20 {
                    s2.upsert(&ent(&format!("thread two unique {i}"), 0.5, NOW))
                        .expect("upsert2");
                }
            });
            t1.join().expect("t1");
            t2.join().expect("t2");
        });
        let fresh = MemoryStore::open(&path).expect("reopen");
        assert_eq!(fresh.len().expect("len"), 40);
        assert_eq!(fresh.recall("thread", 10).expect("r1").len(), 10);
        drop(fresh);
        let _ = std::fs::remove_dir_all(format!("{}.cdb", path.display()));
    }

    #[test]
    fn empty_and_whitespace_legacy_files_start_fresh_with_backup() {
        for bytes in [&b""[..], &b"  \n\t"[..]] {
            let path = temp_path("empty");
            std::fs::write(&path, bytes).expect("write empty legacy");
            let store = MemoryStore::open(&path).expect("empty legacy opens fresh");
            assert!(store.is_empty().expect("empty"));
            store
                .upsert(&ent("after empty entry", 0.5, NOW))
                .expect("upsert on fresh db");
            drop(store);
            let bak = std::path::PathBuf::from(format!("{}.pre-cortexdb.bak", path.display()));
            assert_eq!(
                std::fs::read(&bak).expect("backup exists"),
                bytes.to_vec(),
                "original bytes preserved in backup"
            );
            assert!(!path.exists(), "empty legacy renamed onto backup");
            let _ = std::fs::remove_file(&bak);
            let _ = std::fs::remove_dir_all(format!("{}.cdb", path.display()));
        }
    }

    /// Child entry for the multi-process test (no-op without env).
    #[test]
    fn mp_child_entry() {
        let Ok(role) = std::env::var("PCX3_MEM_ROLE") else {
            return;
        };
        let path = std::env::var("PCX3_MEM_PATH").expect("path env");
        let tag = std::env::var("PCX3_MEM_TAG").unwrap_or_default();
        let store = MemoryStore::open(&path).expect("child open");
        if role == "save" {
            for i in 0..15 {
                store
                    .upsert(&ent(&format!("child {tag} entry {i}"), 0.5, NOW))
                    .expect("child upsert");
            }
        }
    }

    #[test]
    fn multi_process_children_lose_nothing() {
        if std::env::var_os("PCX3_MEM_ROLE").is_some() {
            return;
        }
        let path = temp_path("mp-proc");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        let parent = MemoryStore::open(&path).expect("parent open");
        let exe = std::env::current_exe().expect("exe");
        let mut children = Vec::new();
        for tag in ["a", "b"] {
            children.push(
                std::process::Command::new(&exe)
                    .args([
                        "--exact",
                        "store::tests::migration_tests::mp_child_entry",
                        "--nocapture",
                    ])
                    .env("PCX3_MEM_ROLE", "save")
                    .env("PCX3_MEM_PATH", &path)
                    .env("PCX3_MEM_TAG", tag)
                    .spawn()
                    .expect("spawn child"),
            );
        }
        for child in children {
            let out = child.wait_with_output().expect("wait child");
            assert!(
                out.status.success(),
                "child failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        parent
            .upsert(&ent("parent own entry", 0.5, NOW))
            .expect("parent upsert after children");
        drop(parent);
        let fresh = MemoryStore::open(&path).expect("reopen");
        assert_eq!(fresh.len().expect("len"), 31);
        assert!(!fresh.recall("child", 10).expect("r").is_empty());
        assert_eq!(fresh.recall("parent", 10).expect("r").len(), 1);
        drop(fresh);
        let _ = std::fs::remove_dir_all(format!("{}.cdb", path.display()));
    }
}
