//! Deterministic workload generators: identical keys, value bytes and
//! documents for CortexDB and SQLite. No randomness outside the seeded
//! [`crate::prng::SplitMix64`].

use primecortex_db::Key;

use crate::prng::{SplitMix64, derive_seed};

/// KV table name used by both engines.
pub const KV_TABLE: &str = "kv";
/// FTS table name used by both engines.
pub const FTS_TABLE: &str = "docs";
/// Base seed for bench workload streams.
pub const BENCH_SEED: u64 = 0xC0FF_EE00_1234_5678;
/// Base seed recorded for the torture suites (see `docs/BENCHMARKS.md`).
pub const TORTURE_SEED: u64 = 0x7072_0000_0000_0001;

/// Point key for row `i` (same bytes in both engines).
#[must_use]
pub fn point_key(i: u64) -> Vec<u8> {
    format!("k{i:08}").into_bytes()
}

/// Deterministic value bytes of length `size` for row `i`: a seeded
/// stream per (size, i), so content depends only on (i, size).
#[must_use]
pub fn value_bytes(i: u64, size: usize) -> Vec<u8> {
    let tag = format!("v{i:08}:");
    if size <= tag.len() {
        return tag.as_bytes()[..size].to_vec();
    }
    let mut rng = SplitMix64::new(derive_seed(BENCH_SEED ^ (size as u64), i));
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(tag.as_bytes());
    let mut chunk = [0u8; 8];
    while out.len() < size {
        rng.fill_bytes(&mut chunk);
        let take = (size - out.len()).min(8);
        out.extend_from_slice(&chunk[..take]);
    }
    out
}

/// Composite prefix-scan key for (`session`, `seq`), via the public
/// `Key` builder — byte-identical in both engines.
#[must_use]
pub fn scan_key(session: &str, seq: u64) -> Vec<u8> {
    Key::new().str(session).u64(seq).into_bytes()
}

/// Prefix bytes shared by every row of `session`.
#[must_use]
pub fn scan_prefix(session: &str) -> Vec<u8> {
    Key::new().str(session).into_bytes()
}

/// Session names for the prefix-scan row (`s000`..).
#[must_use]
pub fn scan_session(index: u64) -> String {
    format!("s{index:03}")
}

/// Smallest byte string strictly greater than every string starting
/// with `prefix` (SQL range upper bound), or `None` if none exists.
#[must_use]
pub fn prefix_successor(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut out = prefix.to_vec();
    while let Some(&last) = out.last() {
        if last == 0xFF {
            out.pop();
            continue;
        }
        let n = out.len();
        out[n - 1] = last + 1;
        return Some(out);
    }
    None
}

/// Topic words cycled through FTS documents and queries.
pub const FTS_TOPICS: [&str; 10] = [
    "orbit", "garden", "kernel", "harbor", "meadow", "vector", "lantern", "quartz", "willow",
    "summit",
];
/// The FTS probe term present (with varying frequency) in documents.
pub const FTS_TERM: &str = "quokka";

/// Deterministic FTS document `i`: topic words plus `i`-derived
/// filler; documents with `i % 2 == 0` carry the probe term, stronger
/// (more repetitions) for smaller remainders, so a top-10 by BM25 is
/// well defined and every top hit contains the term.
#[must_use]
pub fn fts_doc(i: u64) -> String {
    let topic = FTS_TOPICS[(i as usize) % FTS_TOPICS.len()];
    let filler = FTS_TOPICS[((i / 10) as usize) % FTS_TOPICS.len()];
    let mut doc = format!("{topic} {filler} common words document number {i} alpha beta gamma ");
    if i.is_multiple_of(2) {
        let reps = 5 - ((i / 2) % 5) as usize;
        for _ in 0..reps {
            doc.push_str(FTS_TERM);
            doc.push(' ');
        }
    }
    doc.push_str("quick brown fox jumps");
    doc
}

/// Document key for FTS row `i` (same bytes in both engines).
#[must_use]
pub fn fts_key(i: u64) -> Vec<u8> {
    format!("doc{i:06}").into_bytes()
}

/// Parse an FTS document key back to its row index.
#[must_use]
pub fn fts_key_index(key: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(key).ok()?;
    text.strip_prefix("doc")?.parse().ok()
}

/// One FTS query string (probe term plus a topic word).
#[must_use]
pub fn fts_query(i: u64) -> String {
    format!("{FTS_TERM} {}", FTS_TOPICS[(i as usize) % FTS_TOPICS.len()])
}

/// Checksum stamped into torture values: SplitMix64 of the sequence
/// number, so torn values are detectable byte-wise.
#[must_use]
pub fn seq_checksum(seq: u64) -> u64 {
    let mut rng = SplitMix64::new(seq ^ 0x5EED_5EED_5EED_5EED);
    rng.next_u64()
}

/// Torture value for sequence `seq`: `seq` LE ‖ checksum LE ‖ pattern
/// fill derived from `seq`. Length 64 bytes.
#[must_use]
pub fn torture_value(seq: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&seq_checksum(seq).to_le_bytes());
    let byte = ((seq % 251) + 1) as u8;
    while out.len() < 64 {
        out.push(byte);
    }
    out
}

/// Validate a torture value; returns the embedded sequence on success.
#[must_use]
pub fn torture_value_seq(value: &[u8]) -> Option<u64> {
    if value.len() != 64 {
        return None;
    }
    let seq = u64::from_le_bytes(value[..8].try_into().ok()?);
    if u64::from_le_bytes(value[8..16].try_into().ok()?) != seq_checksum(seq) {
        return None;
    }
    if value != torture_value(seq).as_slice() {
        return None;
    }
    Some(seq)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generators_deterministic_and_sized() {
        assert_eq!(point_key(7), b"k00000007".to_vec());
        for size in [20usize, 200, 2048, 20_480] {
            let a = value_bytes(123, size);
            let b = value_bytes(123, size);
            assert_eq!(a.len(), size);
            assert_eq!(a, b);
            assert_ne!(a, value_bytes(124, size));
        }
        assert_eq!(value_bytes(3, 5).len(), 5);
        assert_eq!(fts_doc(9), fts_doc(9));
        assert_ne!(fts_doc(9), fts_doc(10));
    }

    #[test]
    fn scan_keys_ordered_within_session() {
        let prefix = scan_prefix("s001");
        let keys: Vec<Vec<u8>> = (0..50u64).map(|s| scan_key("s001", s)).collect();
        for pair in keys.windows(2) {
            assert!(pair[0] < pair[1], "keys must sort by seq");
        }
        assert!(keys.iter().all(|k| k.starts_with(&prefix)));
        assert!(scan_key("s002", 0) > *keys.last().expect("last"));
    }

    #[test]
    fn prefix_successor_bounds() {
        assert_eq!(prefix_successor(b"ab"), Some(b"ac".to_vec()));
        assert_eq!(prefix_successor(&[0xFF, 0xFF]), None);
        assert_eq!(prefix_successor(&[1, 0xFF]), Some(vec![2]));
        assert_eq!(prefix_successor(b""), None);
        let prefix = scan_prefix("s001");
        let hi = prefix_successor(&prefix).expect("successor");
        assert!(scan_key("s001", 999) < hi);
        assert!(scan_key("s002", 0) >= hi);
    }

    #[test]
    fn fts_docs_half_carry_term() {
        let mut with_term = 0u64;
        for i in 0..1_000u64 {
            if fts_doc(i).contains(FTS_TERM) {
                with_term += 1;
            }
        }
        // Exactly the even rows carry the term; top-frequency rows repeat it.
        assert_eq!(with_term, 500);
        assert!(fts_doc(0).matches(FTS_TERM).count() >= 3);
        assert_eq!(fts_key_index(&fts_key(42)), Some(42));
        assert_eq!(fts_key_index(b"nope"), None);
    }

    #[test]
    fn torture_values_roundtrip_and_detect_damage() {
        for seq in [0u64, 1, 41, 1_000_000] {
            assert_eq!(torture_value_seq(&torture_value(seq)), Some(seq));
        }
        let mut damaged = torture_value(7);
        damaged[20] ^= 0xFF;
        assert_eq!(torture_value_seq(&damaged), None);
        assert_eq!(torture_value_seq(&torture_value(7)[..40]), None);
    }
}
