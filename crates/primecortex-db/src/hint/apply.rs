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
    // DB-11: stage rollback state for the apply loop. Small fields
    // (table maps, segment metas, counters) are cloned outright; the
    // data map is restored from a per-entry undo log recorded just
    // before each mutation, so a mid-apply failure (e.g. a crafted
    // __tables entry pointing past EOF) leaves state exactly as it
    // was and the caller's scan fallback sees clean state.
    let saved_tables_by_name = state.tables_by_name.clone();
    let saved_tables_by_id = state.tables_by_id.clone();
    let saved_segments = state.segments.clone();
    let saved_last_txid = state.last_txid;
    let saved_next_table_id = state.next_table_id;
    let saved_applied_segment = state.applied_segment;
    let saved_applied_offset = state.applied_offset;
    let tail_start_len = match &tail {
        Some(t) => t.len(),
        None => 0,
    };
    enum HintUndo {
        Key {
            table_id: u64,
            key: Vec<u8>,
            prev: Option<ValueRef>,
            map_existed: bool,
        },
        Prefix {
            table_id: u64,
            removed: Vec<(Vec<u8>, ValueRef)>,
            map_existed: bool,
        },
    }
    let mut undo: Vec<HintUndo> = Vec::new();
    let mut result: Result<()> = Ok(());
    for entry in &hint.entries {
        let step = (|| -> Result<()> {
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
                tail.push(state.capture_op(
                    dir,
                    entry.table_id,
                    entry.kind,
                    &entry.key,
                    new_value,
                )?);
            }
            // Record the pre-image before mutating data.
            let map_existed = state.data.contains_key(&entry.table_id);
            if entry.kind == OpKind::DeletePrefix {
                let mut removed = Vec::new();
                if let Some(map) = state.data.get(&entry.table_id) {
                    for (key, old_ref) in map.range(entry.key.clone()..) {
                        if !key.starts_with(&entry.key) {
                            break;
                        }
                        removed.push((key.clone(), old_ref.clone()));
                    }
                }
                undo.push(HintUndo::Prefix {
                    table_id: entry.table_id,
                    removed,
                    map_existed,
                });
            } else {
                undo.push(HintUndo::Key {
                    table_id: entry.table_id,
                    key: entry.key.clone(),
                    prev: state.get_ref(entry.table_id, &entry.key).cloned(),
                    map_existed,
                });
            }
            state.apply_hint_op(
                entry.table_id,
                entry.kind,
                &entry.key,
                new_ref,
                system_value.as_deref(),
            );
            state.last_txid = state.last_txid.max(entry.txid);
            Ok(())
        })();
        if let Err(e) = step {
            result = Err(e);
            break;
        }
    }
    if result.is_err() {
        state.tables_by_name = saved_tables_by_name;
        state.tables_by_id = saved_tables_by_id;
        state.segments = saved_segments;
        state.last_txid = saved_last_txid;
        state.next_table_id = saved_next_table_id;
        state.applied_segment = saved_applied_segment;
        state.applied_offset = saved_applied_offset;
        for entry in undo.into_iter().rev() {
            match entry {
                HintUndo::Key {
                    table_id,
                    key,
                    prev,
                    map_existed,
                } => {
                    {
                        let map = state.data.entry(table_id).or_default();
                        match prev {
                            Some(old_ref) => {
                                map.insert(key, old_ref);
                            }
                            None => {
                                map.remove(&key);
                            }
                        }
                    }
                    if !map_existed && state.data.get(&table_id).is_some_and(|m| m.is_empty()) {
                        state.data.remove(&table_id);
                    }
                }
                HintUndo::Prefix {
                    table_id,
                    removed,
                    map_existed,
                } => {
                    {
                        let map = state.data.entry(table_id).or_default();
                        for (key, old_ref) in removed {
                            map.insert(key, old_ref);
                        }
                    }
                    if !map_existed && state.data.get(&table_id).is_some_and(|m| m.is_empty()) {
                        state.data.remove(&table_id);
                    }
                }
            }
        }
        if let Some(tail) = tail {
            tail.truncate(tail_start_len);
        }
        // The undo loop restores `data` directly, bypassing the
        // apply paths that maintain the point index: rebuild it
        // from the restored maps (T1I).
        state.rebuild_point_index();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::apply_hint;
    use crate::codec::frame::OpKind;
    use crate::hint::{HintEntry, HintFile};
    use crate::state::State;

    fn test_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pcx5-hint-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rejected_hint_leaves_state_untouched() {
        // DB-11: a CRC-valid hint whose __tables entry points past
        // EOF fails mid-apply; the loader falls back to scanning on
        // this state, so the partial first entry must be rolled back.
        let dir = test_dir("rollback");
        let segment = "seg-000001-000001.log";
        std::fs::write(dir.join(segment), vec![0u8; 100]).unwrap();
        let mut state = State::new(&[segment.to_string()]);
        let hint = HintFile {
            segment_len: 100,
            entries: vec![
                HintEntry {
                    kind: OpKind::Put,
                    table_id: 1,
                    key: b"k1".to_vec(),
                    txid: 1,
                    value_offset: 10,
                    value_len: 3,
                    record_len: 5,
                    frame_offset: 0,
                    frame_len: 20,
                },
                HintEntry {
                    kind: OpKind::Put,
                    table_id: 0,
                    key: b"t1".to_vec(),
                    txid: 2,
                    value_offset: 99_999,
                    value_len: 8,
                    record_len: 10,
                    frame_offset: 20,
                    frame_len: 30,
                },
            ],
        };
        let result = apply_hint(&mut state, &dir, segment, 0, &hint, None);
        assert!(result.is_err(), "past-EOF __tables read must fail");
        assert_eq!(state.last_txid, 0);
        assert_eq!(state.next_table_id, 1);
        assert!(state.tables_by_name.is_empty());
        assert!(state.tables_by_id.is_empty());
        assert!(state.get_ref(1, b"k1").is_none(), "partial entry leaked");
        assert_eq!(state.segments[0].live_bytes, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
