//! Retention caps and the open-time decay caller (LEARN-13, E5).
//!
//! Caps (defaults documented in `docs/CONFIG.md`):
//! - lessons: [`MAX_LESSONS`] global rows; eviction removes the
//!   lowest-ranked non-force lessons first (force lessons are
//!   exempt — they are deliberate pilot/placebo seeds, not drift).
//!   Enforced inside `prune_lessons_at` (hence also on open).
//! - entries: [`MAX_ENTRIES`] rows; eviction removes the oldest
//!   insertion sequences first. Enforced on file-backed open.
//! - ExpeL pool entries (tagged `expel:*`): [`MAX_POOL_ENTRIES`];
//!   eviction removes the oldest pool sequences first. Enforced
//!   after every `pool_add`.
//!
//! Decay cadence (the real `decay_stale` caller): every
//! file-backed `MemoryStore::open` runs one decay pass with a
//! 30-day half-life, a 7-day minimum age and floor 0.0, after the
//! lesson prune. `decay_stale` is absolute/idempotent, so
//! reopening inside the window changes nothing further.

use primecortex_types::Result;

use super::api::{MemoryStore, T_ENTRIES, T_LESSONS, db_err, entry_key, write_tx};
use super::upsert::decode_entry;

/// Global lesson-row cap (non-force rows evictable).
pub const MAX_LESSONS: usize = 10_000;
/// Global memory-entry cap (oldest sequences evict).
pub const MAX_ENTRIES: usize = 100_000;
/// ExpeL pool-entry cap (oldest pool sequences evict).
pub const MAX_POOL_ENTRIES: usize = 1_000;
/// Open-time decay half-life (30 days).
pub const DECAY_HALF_LIFE_SECS: i64 = 30 * 24 * 60 * 60;
/// Open-time decay minimum age (7 days unused).
pub const DECAY_MIN_AGE_SECS: i64 = 7 * 24 * 60 * 60;
/// Open-time decay confidence floor.
pub const DECAY_FLOOR: f32 = 0.0;

impl MemoryStore {
    /// Evict lowest-ranked non-force lessons until at most `max`
    /// non-force rows remain (ranking: `rank_score` ascending,
    /// then oldest `last_used_at`, then id). Returns rows deleted.
    pub(crate) fn enforce_lesson_cap(&self, max: usize) -> Result<usize> {
        let now = chrono::Utc::now().timestamp();
        let mut lessons: Vec<crate::lessons::Lesson> = crate::lessons::load_all_lessons(self)?
            .into_iter()
            .filter(|l| !l.force)
            .collect();
        if lessons.len() <= max {
            return Ok(0);
        }
        lessons.sort_by(|a, b| {
            a.rank_score(now)
                .partial_cmp(&b.rank_score(now))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.last_used_at.cmp(&b.last_used_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        let excess = lessons.len() - max;
        let victims: Vec<Vec<u8>> = lessons[..excess].iter().map(|l| entry_key(&l.id)).collect();
        let removed = victims.len();
        write_tx(&self.db, |tx| {
            for key in &victims {
                tx.delete(T_LESSONS, key).map_err(db_err)?;
            }
            Ok(removed)
        })
    }

    /// Evict oldest-sequence entries until at most `max` remain.
    /// Returns rows deleted.
    pub(crate) fn enforce_entries_cap(&self, max: usize) -> Result<usize> {
        let rows = self.db.scan_prefix(T_ENTRIES, b"").map_err(db_err)?;
        if rows.len() <= max {
            return Ok(0);
        }
        let mut stored: Vec<(u64, Vec<u8>)> = Vec::with_capacity(rows.len());
        for (key, bytes) in rows {
            let row = decode_entry(&bytes)?;
            stored.push((row.seq, key));
        }
        stored.sort();
        let excess = stored.len() - max;
        let victims: Vec<Vec<u8>> = stored[..excess].iter().map(|(_, k)| k.clone()).collect();
        let removed = victims.len();
        write_tx(&self.db, |tx| {
            for key in &victims {
                tx.delete(T_ENTRIES, key).map_err(db_err)?;
            }
            Ok(removed)
        })
    }

    /// Evict oldest ExpeL pool entries (tag prefix `expel:`)
    /// until at most `max` remain. Returns rows deleted.
    pub(crate) fn enforce_pool_cap(&self, max: usize) -> Result<usize> {
        let rows = self
            .db
            .index_scan(T_ENTRIES, "tag", b"expel:")
            .map_err(db_err)?;
        let mut pool: Vec<(u64, String)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (_, bytes) in rows {
            let row = decode_entry(&bytes)?;
            if seen.insert(row.entry.id.to_string()) {
                pool.push((row.seq, row.entry.id.to_string()));
            }
        }
        if pool.len() <= max {
            return Ok(0);
        }
        pool.sort();
        let excess = pool.len() - max;
        let mut removed = 0usize;
        for (_, id) in pool[..excess].iter() {
            if self.delete(id)? {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// The documented `decay_stale` caller: one open-time decay
    /// pass (30d half-life, 7d minimum age, floor 0.0). Returns
    /// rows whose confidence changed.
    pub(crate) fn decay_on_open(&self) -> Result<usize> {
        let now = chrono::Utc::now().timestamp();
        let changed =
            self.decay_stale(now, DECAY_HALF_LIFE_SECS, DECAY_MIN_AGE_SECS, DECAY_FLOOR)?;
        if changed > 0 {
            tracing::info!("decayed {changed} stale memory entr(ies) on open");
        }
        Ok(changed)
    }

    /// Prune on open: TTL/negative-attribution lessons, the
    /// global lesson cap, the global entries cap, and one decay
    /// pass — in that order. Called by file-backed `open` only.
    pub(crate) fn run_open_retention(&self) -> Result<()> {
        self.prune_expired_lessons_on_open()?;
        let evicted = self.enforce_entries_cap(MAX_ENTRIES)?;
        if evicted > 0 {
            tracing::info!(
                "evicted {evicted} oldest memory entr(ies) over the {MAX_ENTRIES} cap on open"
            );
        }
        self.decay_on_open()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lessons::{Lesson, LessonProvenance};
    use primecortex_types::{MemoryEntry, MemoryKind};

    const NOW: i64 = 1_800_000_000;
    const DAY: i64 = 86_400;

    fn entry(text: &str, confidence: f32, last_used: i64) -> MemoryEntry {
        let mut e = MemoryEntry::new(MemoryKind::Fact, text.to_owned());
        e.confidence = confidence;
        e.last_used_at = last_used;
        e.created_at = last_used;
        e
    }

    fn raw_lesson(id: &str, helpful: i64, force: bool) -> Lesson {
        let mut l = Lesson::new(
            format!("raw {id} `crates/foo/bar.rs` guidance"),
            LessonProvenance::verified("t", "s", NOW),
        );
        l.id = id.to_owned();
        l.injections = 10;
        l.helpful = helpful;
        l.force = force;
        l.created_at = NOW;
        l.last_used_at = NOW;
        l
    }

    fn put_lesson(store: &MemoryStore, lesson: &Lesson) {
        store
            .db_handle()
            .write(|tx| tx.put_json(T_LESSONS, &entry_key(&lesson.id), lesson))
            .expect("put lesson");
    }

    #[test]
    fn lesson_cap_evicts_lowest_ranked_non_force() {
        let store = MemoryStore::in_memory().expect("store");
        for i in 0..6 {
            put_lesson(&store, &raw_lesson(&format!("l{i}"), i, false));
        }
        put_lesson(&store, &raw_lesson("forced", 0, true));
        let removed = store.enforce_lesson_cap(3).expect("cap");
        assert_eq!(removed, 3);
        let remaining: std::collections::HashSet<String> = store
            .all_lessons()
            .expect("all")
            .into_iter()
            .map(|l| l.id)
            .collect();
        assert_eq!(remaining.len(), 4, "3 capped + exempt force: {remaining:?}");
        assert!(remaining.contains("forced"));
        assert!(remaining.contains("l5") && remaining.contains("l4") && remaining.contains("l3"));
        assert!(!remaining.contains("l0"));
    }

    #[test]
    fn entries_cap_evicts_oldest_sequences() {
        let store = MemoryStore::in_memory().expect("store");
        let mut ids = Vec::new();
        for i in 0..6 {
            ids.push(
                store
                    .upsert(&entry(&format!("entry-text-{i}"), 0.8, NOW))
                    .expect("upsert"),
            );
        }
        let removed = store.enforce_entries_cap(3).expect("cap");
        assert_eq!(removed, 3);
        assert_eq!(store.len().expect("len"), 3);
        assert!(store.get(&ids[0]).expect("get").is_none(), "oldest evicted");
        assert!(store.get(&ids[5]).expect("get").is_some(), "newest kept");
    }

    #[test]
    fn pool_cap_evicts_oldest_pool_entries() {
        let store = MemoryStore::in_memory().expect("store");
        for i in 0..6 {
            crate::expel::pool_add(&store, "task", format!("pool summary {i}"), true)
                .expect("pool add");
        }
        // The tag index yields one hit per expel:* key (success
        // tag + task tag), so count distinct primaries.
        let pool_ids = |store: &MemoryStore| -> std::collections::HashSet<String> {
            store
                .db_handle()
                .index_scan(T_ENTRIES, "tag", b"expel:")
                .expect("pool scan")
                .iter()
                .map(|(_, b)| decode_entry(b).expect("decode").entry.id.to_string())
                .collect()
        };
        assert_eq!(pool_ids(&store).len(), 6);
        let removed = store.enforce_pool_cap(3).expect("cap");
        assert_eq!(removed, 3);
        let remaining = pool_ids(&store);
        assert_eq!(remaining.len(), 3);
        for id in &remaining {
            let row = store.get(id).expect("get").expect("row");
            assert!(
                matches!(row.text.chars().last(), Some('3' | '4' | '5')),
                "newest kept: {}",
                row.text
            );
        }
    }

    #[test]
    fn decay_runs_on_file_backed_open() {
        // E5 red/green: reopening a file-backed store decays the
        // stale row (the caller did not exist before T40-C).
        let dir = std::env::temp_dir().join(format!(
            "pcx5-decay-open-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let path = dir.join("memory.db");
        let real_now = chrono::Utc::now().timestamp();
        let stale_id = {
            let store = MemoryStore::open(&path).expect("open 1");
            store
                .upsert(&entry("ancient fact", 0.8, real_now - 60 * DAY))
                .expect("upsert stale")
        };
        // Reopen: the open-time decay pass (30d half-life) scales
        // the 60-day-old row by 0.25 -> 0.2. Before T40-C decay
        // had no caller and the row kept 0.8 across opens.
        let store = MemoryStore::open(&path).expect("open 2");
        let got = store.get(&stale_id).expect("get").expect("row");
        assert!(
            (got.confidence - 0.2).abs() < 1e-5,
            "decayed confidence {} (expected 0.2 after open-time decay)",
            got.confidence
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
