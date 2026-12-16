//! Bounded LRU cache for file-backed values, sharded for reader
//! parallelism.
//!
//! Keys are `ValueRef` identities `(segment_index, offset, len)` — values
//! above `inline_max` only (inline values are already held by the index
//! and are never cached). Each shard is its own LRU behind a mutex, so
//! parallel readers contend only within a shard. Single-shard logic is a
//! hash map into an intrusive doubly-linked list (indices, no unsafe):
//! `head` is most-recently-used, `tail` is the eviction victim.

use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::sync::Mutex;

use crate::db::FastHasher;

/// Cache key: `(segment_index, value_offset, value_len)`.
pub type CacheKey = (usize, u64, u64);

/// Largest value admitted to the cache. Above this, the clone
/// into the cache (every miss pays it) plus the budget a single
/// value occupies costs more than re-reading the value from the
/// OS page cache on the next access; callers also skip the
/// probe for larger values, which are therefore never present.
pub const MAX_CACHED_VALUE_BYTES: usize = 8192;

#[derive(Debug)]
struct Node {
    key: CacheKey,
    value: Vec<u8>,
    size: u64,
    prev: Option<usize>,
    next: Option<usize>,
}

/// One LRU shard. Not internally synchronized; wrapped by [`ShardedCache`].
#[derive(Debug)]
pub struct ValueCache {
    capacity_bytes: u64,
    bytes: u64,
    nodes: Vec<Option<Node>>,
    index: HashMap<CacheKey, usize, BuildHasherDefault<FastHasher>>,
    head: Option<usize>,
    tail: Option<usize>,
    free: Vec<usize>,
}

impl ValueCache {
    /// Create a cache holding at most `capacity_bytes` of values.
    /// `0` disables caching entirely.
    #[must_use]
    pub fn new(capacity_bytes: usize) -> Self {
        Self {
            capacity_bytes: capacity_bytes as u64,
            bytes: 0,
            nodes: Vec::new(),
            index: HashMap::default(),
            head: None,
            tail: None,
            free: Vec::new(),
        }
    }

    /// Number of cached values.
    #[must_use]
    pub fn len(&self) -> usize {
        self.index.len()
    }

    /// Whether the cache holds no values.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// Total cached value bytes.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    fn detach(&mut self, idx: usize) {
        let (prev, next) = match &self.nodes[idx] {
            Some(node) => (node.prev, node.next),
            None => return,
        };
        if let Some(prev_idx) = prev {
            if let Some(node) = &mut self.nodes[prev_idx] {
                node.next = next;
            }
        } else {
            self.head = next;
        }
        if let Some(next_idx) = next {
            if let Some(node) = &mut self.nodes[next_idx] {
                node.prev = prev;
            }
        } else {
            self.tail = prev;
        }
        if let Some(node) = &mut self.nodes[idx] {
            node.prev = None;
            node.next = None;
        }
    }

    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        if let Some(node) = &mut self.nodes[idx] {
            node.prev = None;
            node.next = old_head;
        }
        if let Some(head_idx) = old_head {
            if let Some(node) = &mut self.nodes[head_idx] {
                node.prev = Some(idx);
            }
        } else {
            self.tail = Some(idx);
        }
        self.head = Some(idx);
    }

    fn alloc_node(&mut self, node: Node) -> usize {
        if let Some(idx) = self.free.pop() {
            self.nodes[idx] = Some(node);
            idx
        } else {
            self.nodes.push(Some(node));
            self.nodes.len() - 1
        }
    }

    fn remove_at(&mut self, idx: usize) {
        self.detach(idx);
        if let Some(node) = self.nodes[idx].take() {
            self.bytes = self.bytes.saturating_sub(node.size);
            self.index.remove(&node.key);
            self.free.push(idx);
        }
    }

    /// Look up a value, promoting it to most-recently-used.
    pub fn get(&mut self, key: &CacheKey) -> Option<Vec<u8>> {
        let idx = *self.index.get(key)?;
        let value = self.nodes[idx].as_ref()?.value.clone();
        self.detach(idx);
        self.push_front(idx);
        Some(value)
    }

    /// Insert or replace a value, evicting least-recently-used entries
    /// until the budget fits. Values larger than the budget are not cached.
    pub fn put(&mut self, key: CacheKey, value: Vec<u8>) {
        if self.capacity_bytes == 0 {
            return;
        }
        let size = value.len() as u64;
        if size > self.capacity_bytes || value.len() > MAX_CACHED_VALUE_BYTES {
            self.invalidate(&key);
            return;
        }
        if let Some(&idx) = self.index.get(&key) {
            self.remove_at(idx);
        }
        while self.bytes + size > self.capacity_bytes {
            let Some(tail) = self.tail else { break };
            self.remove_at(tail);
        }
        let idx = self.alloc_node(Node {
            key,
            value,
            size,
            prev: None,
            next: None,
        });
        self.index.insert(key, idx);
        self.bytes += size;
        self.push_front(idx);
    }

    /// Drop one entry, if present.
    pub fn invalidate(&mut self, key: &CacheKey) {
        if let Some(&idx) = self.index.get(key) {
            self.remove_at(idx);
        }
    }

    /// Drop every entry.
    pub fn clear(&mut self) {
        self.nodes.clear();
        self.index.clear();
        self.free.clear();
        self.head = None;
        self.tail = None;
        self.bytes = 0;
    }
}

/// 16-shard cache keyed by `(segment, offset, len)`.
#[derive(Debug)]
pub struct ShardedCache {
    shards: Vec<Mutex<ValueCache>>,
    shard_count: u64,
}

impl ShardedCache {
    /// Number of shards.
    pub const SHARDS: usize = 16;

    /// Create a sharded cache with total budget `capacity_bytes`.
    #[must_use]
    pub fn new(capacity_bytes: usize) -> Self {
        let base = capacity_bytes / Self::SHARDS;
        let extra = capacity_bytes % Self::SHARDS;
        let shards = (0..Self::SHARDS)
            .map(|i| Mutex::new(ValueCache::new(base + usize::from(i < extra))))
            .collect();
        Self {
            shards,
            shard_count: Self::SHARDS as u64,
        }
    }

    fn shard_for(&self, key: &CacheKey) -> usize {
        // splitmix64-style finalizer over the key fields.
        let mut h = (key.0 as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        h ^= key.1.wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
        h ^= key.2.wrapping_mul(0x1656_667B_19E3_7799);
        h ^= h >> 29;
        h ^= h << 17;
        h ^= h >> 32;
        (h % self.shard_count) as usize
    }

    fn lock_shard(&self, key: &CacheKey) -> std::sync::MutexGuard<'_, ValueCache> {
        let idx = self.shard_for(key);
        self.shards[idx].lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Look up a value (promotes within its shard).
    #[must_use]
    pub fn get(&self, key: &CacheKey) -> Option<Vec<u8>> {
        self.lock_shard(key).get(key)
    }

    /// Insert a value (evicting within its shard as needed).
    pub fn put(&self, key: CacheKey, value: Vec<u8>) {
        self.lock_shard(&key).put(key, value);
    }

    /// Drop one entry.
    pub fn invalidate(&self, key: &CacheKey) {
        self.lock_shard(key).invalidate(key);
    }

    /// Drop every entry in every shard.
    pub fn clear(&self) {
        for shard in &self.shards {
            shard.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
    }

    /// Total cached entries across shards.
    #[must_use]
    pub fn len(&self) -> usize {
        self.shards
            .iter()
            .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()).len())
            .sum()
    }

    /// Whether the cache holds no values.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Total cached bytes across shards.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.shards
            .iter()
            .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()).bytes())
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::{ShardedCache, ValueCache};

    fn key(id: u64) -> (usize, u64, u64) {
        (1, id * 100, 10)
    }

    #[test]
    fn lru_eviction_order() {
        let mut cache = ValueCache::new(30);
        cache.put(key(1), vec![1u8; 10]);
        cache.put(key(2), vec![2u8; 10]);
        cache.put(key(3), vec![3u8; 10]);
        assert_eq!(cache.get(&key(1)), Some(vec![1u8; 10]));
        cache.put(key(4), vec![4u8; 10]); // evicts 2
        assert_eq!(cache.get(&key(2)), None);
        assert_eq!(cache.get(&key(1)), Some(vec![1u8; 10]));
        assert_eq!(cache.bytes(), 30);
    }

    #[test]
    fn replace_invalidate_clear() {
        let mut cache = ValueCache::new(100);
        cache.put(key(1), vec![9u8; 5]);
        cache.put(key(1), vec![8u8; 7]);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.bytes(), 7);
        cache.invalidate(&key(1));
        assert_eq!(cache.len(), 0);
        cache.put(key(2), vec![1u8; 3]);
        cache.clear();
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn oversized_and_disabled() {
        let mut cache = ValueCache::new(4);
        cache.put(key(1), vec![1u8; 10]);
        assert_eq!(cache.get(&key(1)), None);
        let mut off = ValueCache::new(0);
        off.put(key(1), vec![1u8; 1]);
        assert_eq!(off.get(&key(1)), None);
    }

    #[test]
    fn admission_cap_skips_large_values() {
        // T1G: values above MAX_CACHED_VALUE_BYTES are never
        // admitted (their miss-clone costs more than a re-read),
        // even with budget to spare; at the cap they are.
        let mut cache = ValueCache::new(1 << 20);
        cache.put(key(1), vec![1u8; super::MAX_CACHED_VALUE_BYTES + 1]);
        assert_eq!(cache.get(&key(1)), None);
        cache.put(key(2), vec![2u8; super::MAX_CACHED_VALUE_BYTES]);
        assert_eq!(
            cache.get(&key(2)),
            Some(vec![2u8; super::MAX_CACHED_VALUE_BYTES])
        );
    }

    #[test]
    fn sharded_round_trip() {
        let cache = ShardedCache::new(1_000_000);
        for i in 0..500u64 {
            cache.put(key(i), vec![i as u8; 10]);
        }
        for i in 0..500u64 {
            assert_eq!(cache.get(&key(i)), Some(vec![i as u8; 10]));
        }
        assert_eq!(cache.len(), 500);
        cache.invalidate(&key(7));
        assert_eq!(cache.get(&key(7)), None);
        cache.clear();
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.bytes(), 0);
    }
}
