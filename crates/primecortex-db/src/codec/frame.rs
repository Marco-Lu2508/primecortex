//! Segment frame codec.
//!
//! Frame (little-endian): `magic "CDB1" | payload_len u32 | crc32c u32 | payload`
//! where the CRC covers `payload_len ‖ payload` (header-inclusive), so a
//! corrupt length in a middle segment is detected instead of silently
//! mis-framing the tail. Payload:
//! `txid u64 | op_count varint | ops`; op:
//! `kind u8 | table_id varint | key_len varint | key | [val_len varint | val]`.
//!
//! Identity vs ordering: a frame's identity is its position
//! `(generation, segment, offset)` — that triple is what
//! `applied_upto` records and what catch-up resumes from. `txid` is only
//! a global monotonic counter used as a gap/order check while applying
//! frames (each applied frame must carry a larger txid than the previous
//! one); rolled-back groups may leave txid gaps, never reordering.

use super::varint::{decode_u64, encode_u64};
use crate::error::{Error, Result};

/// Frame magic bytes.
pub const MAGIC: [u8; 4] = *b"CDB1";
/// Frame header size: magic + payload_len + crc.
pub const HEADER_LEN: u64 = 12;
/// Minimum payload: txid (8) + op_count varint (1).
pub const MIN_PAYLOAD_LEN: u32 = 9;

/// Operation kind byte values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum OpKind {
    /// Insert or replace a key.
    Put = 1,
    /// Remove one key.
    Delete = 2,
    /// Remove every key with a byte prefix.
    DeletePrefix = 3,
}

impl OpKind {
    fn from_byte(byte: u8) -> Result<Self> {
        match byte {
            1 => Ok(Self::Put),
            2 => Ok(Self::Delete),
            3 => Ok(Self::DeletePrefix),
            other => Err(Error::Codec(format!("unknown op kind {other}"))),
        }
    }
}

/// One operation inside a transaction frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Op {
    /// Operation kind.
    pub kind: OpKind,
    /// Numeric table id (0 is the system `__tables` table).
    pub table_id: u64,
    /// Raw key bytes.
    pub key: Vec<u8>,
    /// Value bytes; present iff `kind == Put`.
    pub value: Option<Vec<u8>>,
}

impl Op {
    /// Build a put op.
    #[must_use]
    pub fn put(table_id: u64, key: Vec<u8>, value: Vec<u8>) -> Self {
        Self {
            kind: OpKind::Put,
            table_id,
            key,
            value: Some(value),
        }
    }

    /// Build a delete op.
    #[must_use]
    pub fn delete(table_id: u64, key: Vec<u8>) -> Self {
        Self {
            kind: OpKind::Delete,
            table_id,
            key,
            value: None,
        }
    }

    /// Build a delete-prefix op.
    #[must_use]
    pub fn delete_prefix(table_id: u64, prefix: Vec<u8>) -> Self {
        Self {
            kind: OpKind::DeletePrefix,
            table_id,
            key: prefix,
            value: None,
        }
    }
}

/// Byte location of one op's value inside a payload (for file-backed
/// values) plus the op's total encoded length (for live/dead accounting).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpLoc {
    /// Offset of the value bytes within the payload, if the op carries one.
    pub value_offset: Option<u64>,
    /// Encoded op length in bytes (kind byte through the end of the value).
    pub record_len: u64,
}

/// Borrowed view of one op for encoding without cloning key/value
/// payloads (the commit leader encodes from `FrameOp`s directly).
#[derive(Debug, Clone, Copy)]
pub(crate) struct OpRef<'a> {
    /// Operation kind.
    pub kind: OpKind,
    /// Numeric table id.
    pub table_id: u64,
    /// Raw key bytes.
    pub key: &'a [u8],
    /// Value bytes; present iff `kind == Put`.
    pub value: Option<&'a [u8]>,
}

/// Encode one transaction frame from borrowed ops, appending it to
/// `out` and returning per-op locations. See [`encode_frame_into`].
pub(crate) fn encode_frame_into_iter<'a>(
    out: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
    txid: u64,
    op_count: usize,
    ops: impl Iterator<Item = OpRef<'a>>,
) -> Result<Vec<OpLoc>> {
    scratch.clear();
    // Encode the payload directly into `out` behind a 12-byte
    // header placeholder (backpatched below once the length and
    // CRC are known), avoiding a staging copy of every payload.
    let header_start = out.len();
    out.extend_from_slice(&[0u8; 12]);
    let payload_start = out.len();
    out.extend_from_slice(&txid.to_le_bytes());
    encode_u64(op_count as u64, out);
    let mut locs = Vec::with_capacity(op_count);
    for op in ops {
        let record_start = out.len() - payload_start;
        out.push(op.kind as u8);
        encode_u64(op.table_id, out);
        encode_u64(op.key.len() as u64, out);
        out.extend_from_slice(op.key);
        let value_offset = match (op.kind, op.value) {
            (OpKind::Put, Some(value)) => {
                encode_u64(value.len() as u64, out);
                let at = (out.len() - payload_start) as u64;
                out.extend_from_slice(value);
                Some(at)
            }
            (OpKind::Put, None) => {
                return Err(Error::Codec("put op without value".into()));
            }
            _ => None,
        };
        locs.push(OpLoc {
            value_offset,
            record_len: (out.len() - payload_start - record_start) as u64,
        });
    }
    let payload_len = out.len() - payload_start;
    let payload_len_u32 =
        u32::try_from(payload_len).map_err(|_| Error::Codec("frame payload too large".into()))?;
    let len_bytes = payload_len_u32.to_le_bytes();
    out[header_start + 4..header_start + 8].copy_from_slice(&len_bytes);
    // CRC covers payload_len ‖ payload (the placeholder CRC slot
    // between them is not part of the covered bytes).
    let mut hasher = super::crc::Crc32c::new();
    hasher.update(&out[header_start + 4..header_start + 8]);
    hasher.update(&out[header_start + 12..]);
    out[header_start..header_start + 4].copy_from_slice(&MAGIC);
    out[header_start + 8..header_start + 12].copy_from_slice(&hasher.finish().to_le_bytes());
    Ok(locs)
}

/// Encode one transaction frame, appending it to `out` (the caller's
/// reusable encode buffer) and returning per-op locations (offsets
/// relative to the payload start). `scratch` is a reusable payload
/// staging buffer owned by the caller; it is cleared on entry. The CRC
/// covers `payload_len‖payload`.
pub fn encode_frame_into(
    out: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
    txid: u64,
    ops: &[Op],
) -> Result<Vec<OpLoc>> {
    encode_frame_into_iter(
        out,
        scratch,
        txid,
        ops.len(),
        ops.iter().map(|op| OpRef {
            kind: op.kind,
            table_id: op.table_id,
            key: &op.key,
            value: op.value.as_deref(),
        }),
    )
}

/// Encode one transaction frame into a fresh buffer.
pub fn encode_frame(txid: u64, ops: &[Op]) -> Result<(Vec<u8>, Vec<OpLoc>)> {
    let mut frame = Vec::with_capacity(64);
    let mut scratch = Vec::with_capacity(64);
    let locs = encode_frame_into(&mut frame, &mut scratch, txid, ops)?;
    Ok((frame, locs))
}

/// Decode a payload into `(txid, ops, locs)`. Strict: trailing bytes,
/// truncated fields and unknown op kinds are errors.
pub fn decode_payload(payload: &[u8]) -> Result<(u64, Vec<Op>, Vec<OpLoc>)> {
    if payload.len() < 8 {
        return Err(Error::Codec("payload shorter than txid".into()));
    }
    let txid = u64::from_le_bytes(payload[..8].try_into().unwrap_or_default());
    let mut pos = 8usize;
    let op_count = decode_u64(payload, &mut pos)?;
    let mut ops = Vec::new();
    let mut locs = Vec::new();
    for _ in 0..op_count {
        let record_start = pos;
        let Some(&kind_byte) = payload.get(pos) else {
            return Err(Error::Codec("op past end of payload".into()));
        };
        pos += 1;
        let kind = OpKind::from_byte(kind_byte)?;
        let table_id = decode_u64(payload, &mut pos)?;
        let key_len = usize::try_from(decode_u64(payload, &mut pos)?)
            .map_err(|_| Error::Codec("key length overflow".into()))?;
        let key = take_bytes(payload, &mut pos, key_len)?;
        let (value, value_offset) = if kind == OpKind::Put {
            let val_len = usize::try_from(decode_u64(payload, &mut pos)?)
                .map_err(|_| Error::Codec("value length overflow".into()))?;
            let at = pos as u64;
            (Some(take_bytes(payload, &mut pos, val_len)?), Some(at))
        } else {
            (None, None)
        };
        ops.push(Op {
            kind,
            table_id,
            key,
            value,
        });
        locs.push(OpLoc {
            value_offset,
            record_len: (pos - record_start) as u64,
        });
    }
    if pos != payload.len() {
        return Err(Error::Codec("trailing bytes in payload".into()));
    }
    Ok((txid, ops, locs))
}

fn take_bytes(data: &[u8], pos: &mut usize, len: usize) -> Result<Vec<u8>> {
    let end = pos
        .checked_add(len)
        .filter(|&end| end <= data.len())
        .ok_or_else(|| Error::Codec("field past end of payload".into()))?;
    let bytes = data[*pos..end].to_vec();
    *pos = end;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::{Op, OpKind, decode_payload, encode_frame};

    #[test]
    fn round_trip_all_kinds() {
        let ops = vec![
            Op::put(1, b"alpha".to_vec(), b"one".to_vec()),
            Op::put(0, b"__tables-entry".to_vec(), Vec::new()),
            Op::delete(2, b"beta".to_vec()),
            Op::delete_prefix(3, b"sess/42/".to_vec()),
            Op::put(4, Vec::new(), vec![7u8; 5000]),
        ];
        let (frame, locs) = encode_frame(99, &ops).unwrap();
        let payload = &frame[12..];
        let (txid, decoded, decoded_locs) = decode_payload(payload).unwrap();
        assert_eq!(txid, 99);
        assert_eq!(decoded, ops);
        assert_eq!(locs, decoded_locs);
        // Value offsets point at the actual value bytes within the payload.
        let value_at = locs[0].value_offset.unwrap() as usize;
        assert_eq!(&payload[value_at..value_at + 3], b"one");
        assert_eq!(decoded[3].kind, OpKind::DeletePrefix);
    }

    #[test]
    fn header_layout() {
        let (frame, _) = encode_frame(1, &[Op::put(1, b"k".into(), b"v".into())]).unwrap();
        assert_eq!(&frame[..4], b"CDB1");
        let payload_len = u32::from_le_bytes(frame[4..8].try_into().unwrap());
        assert_eq!(payload_len as usize, frame.len() - 12);
    }

    #[test]
    fn rejects_garbage() {
        assert!(decode_payload(b"short").is_err());
        // txid 0, op_count 0: exactly 9 bytes is a valid empty payload.
        assert!(decode_payload(&[0u8; 9]).is_ok());
        assert!(decode_payload(&[0u8; 20]).is_err()); // trailing bytes
        let mut trailing = Vec::new();
        trailing.extend_from_slice(&5u64.to_le_bytes());
        trailing.push(0); // op_count 0
        trailing.push(9); // trailing junk
        assert!(decode_payload(&trailing).is_err());
    }

    #[test]
    fn put_without_value_is_rejected() {
        let bad = Op {
            kind: OpKind::Put,
            table_id: 1,
            key: b"k".to_vec(),
            value: None,
        };
        assert!(encode_frame(1, &[bad]).is_err());
    }
}
