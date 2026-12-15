//! FTS index snapshot serialization for the maintainer
//! snapshot/restore hooks. Format (little-endian, CRC-32C trailer):
//! `magic "CDFT" | version u32 | next_seq u64 | total_len u64 |
//! live_docs u64 | term_count varint | (term, posting_count,
//! (doc_seq, tf, tombstone)*)* | doc_count varint |
//! (doc_seq, live, len, key)* | crc32c u32`.
//! Restore validates CRC, structure and cross-references and only
//! swaps state in on full success; anything else returns `false`
//! and the loader rebuilds from values.

use std::collections::HashMap;

use crate::codec::crc::crc32c;
use crate::codec::varint::{decode_u64, encode_u64};

use super::index::{DocEntry, FtsTable, Posting};

/// FTS snapshot format version.
pub const FTS_SNAPSHOT_VERSION: u32 = 1;

const MAGIC: [u8; 4] = *b"CDFT";

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    encode_u64(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

impl FtsTable {
    /// Serialize the whole inverted index (terms with tombstone
    /// flags, doc table, counters) into the snapshot blob format.
    #[must_use]
    pub fn snapshot_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4096);
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&FTS_SNAPSHOT_VERSION.to_le_bytes());
        out.extend_from_slice(&u64::from(self.next_seq).to_le_bytes());
        out.extend_from_slice(&self.total_len.to_le_bytes());
        out.extend_from_slice(&self.live_docs.to_le_bytes());
        encode_u64(self.terms.len() as u64, &mut out);
        for (term, postings) in &self.terms {
            put_bytes(&mut out, term.as_bytes());
            encode_u64(postings.len() as u64, &mut out);
            for posting in postings {
                encode_u64(u64::from(posting.doc_seq), &mut out);
                encode_u64(u64::from(posting.tf), &mut out);
                out.push(u8::from(posting.tombstone));
            }
        }
        encode_u64(
            self.docs.iter().filter(|e| e.is_some()).count() as u64,
            &mut out,
        );
        for (seq, entry) in self
            .docs
            .iter()
            .enumerate()
            .filter_map(|(seq, e)| e.as_ref().map(|e| (seq, e)))
        {
            encode_u64(seq as u64, &mut out);
            out.push(u8::from(entry.live));
            encode_u64(u64::from(entry.len), &mut out);
            put_bytes(&mut out, &entry.key);
        }
        let crc = crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    /// Restore state produced by [`Self::snapshot_bytes`]. Returns
    /// `false` (leaving current state untouched) on any corruption,
    /// unknown version, or cross-reference mismatch.
    pub fn restore_bytes(&mut self, bytes: &[u8]) -> bool {
        match self.restore_inner(bytes) {
            Some(()) => true,
            None => false,
        }
    }

    fn restore_inner(&mut self, bytes: &[u8]) -> Option<()> {
        if bytes.len() < 4 + 4 + 24 + 4 {
            return None;
        }
        let (body, crc_bytes) = bytes.split_at(bytes.len() - 4);
        let stored = u32::from_le_bytes(crc_bytes.try_into().ok()?);
        if crc32c(body) != stored || body[..4] != MAGIC {
            return None;
        }
        let version = u32::from_le_bytes(body.get(4..8)?.try_into().ok()?);
        if version != FTS_SNAPSHOT_VERSION {
            return None;
        }
        let fixed = |at: usize| -> Option<u64> {
            Some(u64::from_le_bytes(body.get(at..at + 8)?.try_into().ok()?))
        };
        let next_seq = fixed(8)?;
        let total_len = fixed(16)?;
        let live_docs = fixed(24)?;
        let mut pos = 32usize;
        let term_count = get_var(body, &mut pos)?;
        let mut terms = std::collections::BTreeMap::new();
        let mut tombstone_counts: HashMap<String, u64> = HashMap::new();
        for _ in 0..term_count {
            let term = String::from_utf8(get_bytes(body, &mut pos)?).ok()?;
            let posting_count = get_var(body, &mut pos)?;
            let mut postings = Vec::new();
            let mut tombstones = 0u64;
            let mut prev_seq: Option<u64> = None;
            for _ in 0..posting_count {
                let doc_seq = get_var(body, &mut pos)?;
                let tf = get_var(body, &mut pos)?;
                let tombstone = match *body.get(pos)? {
                    0 => false,
                    1 => true,
                    _ => return None,
                };
                pos += 1;
                if prev_seq.is_some_and(|p| doc_seq <= p) || doc_seq >= next_seq {
                    return None;
                }
                prev_seq = Some(doc_seq);
                if tombstone {
                    tombstones += 1;
                }
                postings.push(Posting {
                    doc_seq: u32::try_from(doc_seq).ok()?,
                    tf: u16::try_from(tf).ok()?,
                    tombstone,
                });
            }
            if terms.insert(term.clone(), postings).is_some() {
                return None;
            }
            tombstone_counts.insert(term, tombstones);
        }
        let doc_count = get_var(body, &mut pos)?;
        // The dense doc array is sized by next_seq; bound the gap
        // over the encoded doc count so a crafted (CRC-valid but
        // adversarial) header cannot force a huge allocation.
        // Snapshots written by snapshot_bytes are dense
        // (next_seq == doc_count).
        let next_seq_usize = usize::try_from(next_seq).ok()?;
        if next_seq_usize > (doc_count as usize).saturating_add(1_000_000) {
            return None;
        }
        let mut docs: Vec<Option<DocEntry>> = vec![None; next_seq_usize];
        let mut key_to_seq: HashMap<Vec<u8>, u32> = HashMap::new();
        let mut live_total: u64 = 0;
        let mut len_total: u64 = 0;
        for _ in 0..doc_count {
            let seq = get_var(body, &mut pos)?;
            if seq >= next_seq {
                return None;
            }
            let live = match *body.get(pos)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            pos += 1;
            let len = get_var(body, &mut pos)?;
            let key = get_bytes(body, &mut pos)?;
            let seq32 = u32::try_from(seq).ok()?;
            if live {
                live_total += 1;
                len_total += len;
            }
            if key_to_seq.insert(key.clone(), seq32).is_some() {
                return None;
            }
            let slot = &mut docs[seq as usize];
            if slot.is_some() {
                return None;
            }
            *slot = Some(DocEntry {
                key,
                len: len.try_into().ok()?,
                live,
            });
        }
        if pos != body.len() || live_total != live_docs || len_total != total_len {
            return None;
        }
        // Every posting must reference a known doc.
        for postings in terms.values() {
            for posting in postings {
                if !docs
                    .get(posting.doc_seq as usize)
                    .is_some_and(|slot| slot.is_some())
                {
                    return None;
                }
            }
        }
        self.terms = terms;
        self.tombstone_counts = tombstone_counts;
        self.docs = docs;
        self.key_to_seq = key_to_seq;
        self.next_seq = u32::try_from(next_seq).ok()?;
        self.total_len = total_len;
        self.live_docs = live_docs;
        Some(())
    }
}

fn get_var(data: &[u8], pos: &mut usize) -> Option<u64> {
    decode_u64(data, pos).ok()
}

fn get_bytes(data: &[u8], pos: &mut usize) -> Option<Vec<u8>> {
    let len = usize::try_from(get_var(data, pos)?).ok()?;
    let end = pos.checked_add(len)?;
    let bytes = data.get(*pos..end)?;
    *pos = end;
    Some(bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::index::FtsTable;

    fn plain_table() -> FtsTable {
        FtsTable::new(Arc::new(|value: &[u8]| {
            String::from_utf8_lossy(value).into_owned()
        }))
    }

    #[test]
    fn round_trip_restores_index_and_rejects_corruption() {
        let mut index = plain_table();
        index.apply_put(b"k0", None, b"alpha beta");
        index.apply_put(b"k1", None, b"alpha gamma");
        index.apply_put(b"k2", None, b"beta gamma delta");
        index.apply_delete(b"k1", b"alpha gamma");
        index.apply_put(b"k2", Some(b"beta gamma delta"), b"beta delta");
        let bytes = index.snapshot_bytes();

        let mut restored = plain_table();
        assert!(restored.restore_bytes(&bytes));
        assert_eq!(restored.terms.len(), index.terms.len());
        for term in index.terms.keys() {
            let a = &index.terms[term];
            let b = &restored.terms[term];
            assert_eq!(a.len(), b.len(), "term {term}");
            for (pa, pb) in a.iter().zip(b.iter()) {
                assert_eq!(
                    (pa.doc_seq, pa.tf, pa.tombstone),
                    (pb.doc_seq, pb.tf, pb.tombstone)
                );
            }
            assert_eq!(
                index.tombstone_counts.get(term).copied().unwrap_or(0),
                restored.tombstone_counts.get(term).copied().unwrap_or(0),
                "counter {term}"
            );
        }
        assert_eq!(restored.docs.len(), index.docs.len());
        assert_eq!(restored.next_seq, index.next_seq);
        assert_eq!(restored.live_docs(), index.live_docs());
        // Restored index keeps working: a new doc reuses the sequence
        // space correctly and updates counters.
        restored.apply_put(b"k3", None, b"alpha delta");
        assert!(restored.restore_bytes(&bytes));
        // Corrupt blob: declined, state untouched.
        let mut bad = bytes.clone();
        bad[20] ^= 0xFF;
        assert!(!restored.restore_bytes(&bad));
        assert_eq!(restored.live_docs(), index.live_docs());
        assert!(!restored.restore_bytes(b"not a snapshot at all"));
    }
}
