//! Vector index snapshot serialization for the maintainer
//! snapshot/restore hooks. Format (little-endian, CRC-32C trailer):
//! `magic "CDVE" | version u32 | dims u64 | wrong_dims u64 |
//! zero_vectors u64 | entry_count varint |
//! (key, dims f32 components)* | crc32c u32`.
//! Restore validates CRC, version, dimensionality against the
//! registered definition, and finiteness; anything else returns
//! `false` and the loader rebuilds from values.

use crate::codec::crc::crc32c;
use crate::codec::varint::{decode_u64, encode_u64};

use super::VectorTable;

/// Vector snapshot format version.
pub const VECTOR_SNAPSHOT_VERSION: u32 = 1;

const MAGIC: [u8; 4] = *b"CDVE";

impl VectorTable {
    /// Serialize all normalized vectors plus rejection counters.
    #[must_use]
    pub fn snapshot_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4096);
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&VECTOR_SNAPSHOT_VERSION.to_le_bytes());
        out.extend_from_slice(&(self.dims as u64).to_le_bytes());
        out.extend_from_slice(&self.wrong_dims.to_le_bytes());
        out.extend_from_slice(&self.zero_vectors.to_le_bytes());
        encode_u64(self.docs.len() as u64, &mut out);
        for (key, vector) in &self.docs {
            encode_u64(key.len() as u64, &mut out);
            out.extend_from_slice(key);
            for component in vector {
                out.extend_from_slice(&component.to_le_bytes());
            }
        }
        let crc = crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    /// Restore vectors produced by [`Self::snapshot_bytes`].
    /// Returns `false` (state untouched) on corruption, version or
    /// dimensionality mismatch, or non-finite components.
    pub fn restore_bytes(&mut self, bytes: &[u8]) -> bool {
        if bytes.len() < 4 + 4 + 24 + 4 {
            return false;
        }
        let (body, crc_bytes) = bytes.split_at(bytes.len() - 4);
        let stored = u32::from_le_bytes(crc_bytes.try_into().unwrap_or_default());
        if crc32c(body) != stored || body[..4] != MAGIC {
            return false;
        }
        let version = u32::from_le_bytes(
            body.get(4..8)
                .unwrap_or(&[0; 4])
                .try_into()
                .unwrap_or_default(),
        );
        if version != VECTOR_SNAPSHOT_VERSION {
            return false;
        }
        let fixed = |at: usize| -> Option<u64> {
            Some(u64::from_le_bytes(body.get(at..at + 8)?.try_into().ok()?))
        };
        let (Some(dims), Some(wrong_dims), Some(zero_vectors)) = (fixed(8), fixed(16), fixed(24))
        else {
            return false;
        };
        if dims as usize != self.dims {
            return false;
        }
        let mut pos = 32usize;
        let Some(count) = decode_u64(body, &mut pos).ok() else {
            return false;
        };
        let mut docs = std::collections::BTreeMap::new();
        for _ in 0..count {
            let Some(key_len) = decode_u64(body, &mut pos).ok() else {
                return false;
            };
            let Ok(key_len) = usize::try_from(key_len) else {
                return false;
            };
            let Some(key) = body.get(pos..pos + key_len).map(<[u8]>::to_vec) else {
                return false;
            };
            pos += key_len;
            let byte_len = match self.dims.checked_mul(4) {
                Some(n) => n,
                None => return false,
            };
            let Some(raw) = body.get(pos..pos + byte_len) else {
                return false;
            };
            pos += byte_len;
            let mut vector = Vec::with_capacity(self.dims);
            for chunk in raw.as_chunks::<4>().0 {
                let component = f32::from_le_bytes(*chunk);
                if !component.is_finite() {
                    return false;
                }
                vector.push(component);
            }
            if docs.insert(key, vector).is_some() {
                return false;
            }
        }
        if pos != body.len() {
            return false;
        }
        self.docs = docs;
        self.wrong_dims = wrong_dims;
        self.zero_vectors = zero_vectors;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::super::{VectorDef, VectorMaintainer};
    use crate::maintainer::Maintainer;

    fn maintainer() -> VectorMaintainer {
        let m = VectorMaintainer::new();
        m.register_table(
            "v",
            Some(&VectorDef::new(3, |value: &[u8]| {
                if value.len() < 12 {
                    return None;
                }
                Some(
                    value
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .take(3)
                        .map(|chunk| f32::from_le_bytes(*chunk))
                        .collect(),
                )
            })),
        );
        m
    }

    fn vec3(a: f32, b: f32, c: f32) -> Vec<u8> {
        let mut out = Vec::new();
        for x in [a, b, c] {
            out.extend_from_slice(&x.to_le_bytes());
        }
        out
    }

    #[test]
    fn round_trip_restores_vectors_and_rejects_corruption() {
        let m = maintainer();
        m.on_put("v", b"a", None, &vec3(1.0, 0.0, 0.0));
        m.on_put("v", b"b", None, &vec3(0.0, 2.0, 0.0));
        // Wrong dims are rejected and counted; counters snapshot too.
        m.on_put(
            "v",
            b"c",
            None,
            &[1.0f32.to_le_bytes(), 2.0f32.to_le_bytes()].concat(),
        );
        let bytes = m.snapshot("v").expect("snapshot blob");

        let restored = maintainer();
        assert!(restored.restore("v", &bytes));
        let query = [1.0f32, 0.2, 0.0];
        assert_eq!(
            restored.search("v", &query, None, 2),
            m.search("v", &query, None, 2)
        );
        assert_eq!(restored.wrong_dims(), m.wrong_dims());
        // Corrupt blob: declined, prior state untouched.
        let mut bad = bytes.clone();
        bad[20] ^= 0xFF;
        assert!(!restored.restore("v", &bad));
        assert_eq!(
            restored.search("v", &query, None, 2),
            m.search("v", &query, None, 2)
        );
        assert!(!restored.restore("v", b"junk"));
        // Unregistered table: no snapshot, no restore.
        assert!(restored.snapshot("nope").is_none());
        assert!(!restored.restore("nope", &bytes));
    }
}
