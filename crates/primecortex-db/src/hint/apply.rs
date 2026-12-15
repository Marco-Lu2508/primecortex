//! Hint loading/building/application (see the parent module).

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::codec::frame::{HEADER_LEN, OpKind};
use crate::error::{Error, Result};
use crate::segment::scan_frames_fast;
use crate::state::{SYSTEM_TABLE_ID, State, ValueRef};

use super::{HintEntry, HintFile, encode_hint, hint_name, parse_hint};

/// Load the hint for `segment` when it exists, parses, and was
/// built for a logical length no greater than the segment's
/// physical file length `segment_file_len` (preallocated files are
/// physically longer than their logical end; a hint built for more
/// bytes than the file now holds is stale/truncated and rejected).
/// `None` otherwise.
#[must_use]
pub fn load_hint(dir: &Path, segment: &str, segment_file_len: u64) -> Option<HintFile> {
    let data = std::fs::read(dir.join(hint_name(segment))).ok()?;
    let hint = parse_hint(&data).ok()?;
    (hint.segment_len <= segment_file_len).then_some(hint)
}

/// Build the hint entries for a segment by scanning its frames. The
/// segment must be closed (no concurrent appends).
pub fn build_hint(dir: &Path, segment: &str) -> Result<HintFile> {
    let outcome = scan_frames_fast(&dir.join(segment), 0)?;
    let mut entries = Vec::new();
    for frame in &outcome.frames {
        for (op, loc) in frame.ops.iter().zip(frame.locs.iter()) {
            let (value_offset, value_len) = match (op.kind, loc.value_offset) {
                (OpKind::Put, Some(rel)) => {
                    let len = op.value.as_ref().map_or(0, Vec::len) as u64;
                    (frame.offset + HEADER_LEN + rel, len)
                }
                _ => (0, 0),
            };
            entries.push(HintEntry {
                kind: op.kind,
                table_id: op.table_id,
                key: op.key.clone(),
                txid: frame.txid,
                value_offset,
                value_len,
                record_len: loc.record_len,
                frame_offset: frame.offset,
                frame_len: frame.frame_len,
            });
        }
    }
    Ok(HintFile {
        segment_len: outcome.valid_len,
        entries,
    })
}

/// Build and atomically store the hint for a closed segment. The
/// `IoHook` is deliberately not consulted (see module docs).
pub fn write_hint(dir: &Path, segment: &str) -> Result<()> {
    let hint = build_hint(dir, segment)?;
    crate::manifest::write_atomic(dir, &hint_name(segment), &encode_hint(&hint), None)
}

/// Remove a segment's hint file, best effort.
pub fn remove_hint(dir: &Path, segment: &str) {
    let _ = std::fs::remove_file(dir.join(hint_name(segment)));
}

fn read_at(dir: &Path, segment: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
    let len =
        usize::try_from(len).map_err(|_| Error::Codec("hint value length overflow".into()))?;
    let mut file = std::fs::File::open(dir.join(segment))?;
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

/// Apply one closed segment's hint entries to `state` in order,
/// updating `last_txid`. Puts become file refs (lazy CRC applies on
/// read); `__tables` values are read from the segment. Returns
/// `Corruption` on a txid order violation, mirroring frame replay.
pub fn apply_hint(
    state: &mut State,
    dir: &Path,
    segment: &str,
    seg_idx: usize,
    hint: &HintFile,
    tail: Option<&mut Vec<crate::state::AppliedOp>>,
) -> Result<()> {
    // Pre-validate order so a rejected hint leaves state untouched
    // and the caller can fall back to scanning the segment. Order
    // is within this segment only (DB-2): entries of one frame share
    // its txid, and a selective-compaction block can carry txids
    // ahead of the previously replayed segment's maximum.
    let mut prev_txid = 0u64;
    let mut prev_frame_offset = 0u64;
    let mut first = true;
    for entry in &hint.entries {
        let bad = !first
            && (entry.frame_offset < prev_frame_offset
                || (entry.frame_offset == prev_frame_offset && entry.txid != prev_txid)
                || (entry.frame_offset > prev_frame_offset && entry.txid <= prev_txid));
        if bad {
            return Err(Error::Corruption {
                segment: segment.to_string(),
                offset: entry.frame_offset,
            });
        }
        first = false;
        prev_txid = entry.txid;
        prev_frame_offset = entry.frame_offset;
    }
    let mut tail = tail;
    for entry in &hint.entries {
        let (new_ref, system_value) = if entry.kind == OpKind::Put {
            let file_ref = ValueRef::File {
                segment: seg_idx,
                offset: entry.value_offset,
                len: entry.value_len,
                record_len: entry.record_len,
                frame_offset: entry.frame_offset,
                frame_len: entry.frame_len,
            };
            let sys = if entry.table_id == SYSTEM_TABLE_ID {
                Some(read_at(dir, segment, entry.value_offset, entry.value_len)?)
            } else {
                None
            };
            (Some(file_ref), sys)
        } else {
            (None, None)
        };
        if let Some(tail) = tail.as_deref_mut() {
            let new_value = if entry.kind == OpKind::Put {
                match &system_value {
                    Some(value) => Some(value.clone()),
                    None => Some(read_at(dir, segment, entry.value_offset, entry.value_len)?),
                }
            } else {
                None
            };
            tail.push(state.capture_op(dir, entry.table_id, entry.kind, &entry.key, new_value)?);
        }
        state.apply_hint_op(
            entry.table_id,
            entry.kind,
            &entry.key,
            new_ref,
            system_value.as_deref(),
        );
        state.last_txid = state.last_txid.max(entry.txid);
    }
    Ok(())
}
