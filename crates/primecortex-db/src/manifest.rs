//! `MANIFEST` file: format version, generation, segment list, snapshot
//! name and trash list. Binary layout (little-endian, CRC-32C trailer
//! over all preceding bytes): `magic "CDBM" | format_version u32 |
//! generation u64 | snapshot_flag u8 [len varint | name] |
//! segment_count varint | (len varint | name)* |
//! trash_count varint | (len varint | name)* | crc32c u32`.
//! Manifests written before the trash list existed end after the
//! segment list and parse with an empty trash list.
//!
//! Writes are atomic: tmp file + `sync_all` + rename + directory fsync.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::codec::crc::crc32c;
use crate::codec::varint::{decode_u64, encode_u64};
use crate::error::{Error, Result};
use crate::options::{FORMAT_VERSION, IoHook};

const MAGIC: [u8; 4] = *b"CDBM";
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Fsync a directory so a rename inside it survives a crash (Unix).
/// No-op on platforms without directory handles.
pub fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

/// Write `data` to `path` atomically: tmp file in the same directory,
/// `sync_all`, rename over the target, then directory fsync. When a hook
/// is installed it is consulted before the rename.
pub fn write_atomic(
    dir: &Path,
    file_name: &str,
    data: &[u8],
    hook: Option<&dyn IoHook>,
) -> Result<()> {
    let counter = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!("{file_name}.tmp-{}-{counter}", std::process::id());
    let tmp_path = dir.join(&tmp_name);
    {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        // T1F item 5: files the db crate creates are 0600 on Unix
        // (existing files are not chmodded).
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut tmp = opts.open(&tmp_path)?;
        tmp.write_all(data)?;
        tmp.sync_all()?;
    }
    let target = dir.join(file_name);
    if let Some(hook) = hook {
        hook.on_rename(&tmp_path, &target)?;
    }
    std::fs::rename(&tmp_path, &target)?;
    sync_dir(dir)
}

/// Attempt to delete every file in `trash` (consulting the hook
/// before each delete when present). Entries whose file is gone or
/// removed drop out; failures stay. Returns true when the list
/// changed. Used by compaction and by open-time recovery.
pub fn retry_trash(dir: &Path, trash: &mut Vec<String>, hook: Option<&dyn IoHook>) -> bool {
    let before = trash.len();
    trash.retain(|name| {
        // Defense in depth (DB-10): a name that is not a canonical
        // segment file is dropped from the list without ever being
        // joined onto `dir` for deletion.
        if !valid_segment_name(name) {
            return false;
        }
        let path = dir.join(name);
        if let Some(hook) = hook
            && hook.on_delete(&path).is_err()
        {
            return true;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => false,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => true,
        }
    });
    trash.len() != before
}

/// Canonical segment file name check (DB-10): names read from disk
/// must round-trip through `seg-GGGGGG-NNNNNN.log` formatting exactly,
/// so no path separator, `..`, or non-numeric component can escape
/// the database directory when joined onto it.
fn valid_segment_name(name: &str) -> bool {
    match crate::segment::parse_segment_name(name) {
        Some((generation, seq)) => crate::segment::segment_name(generation, seq) == name,
        None => false,
    }
}

/// Canonical snapshot file name check (DB-10): `snap-GGGGGG-TTTTTT.idx`
/// round-trip, same rationale as [`valid_segment_name`].
fn valid_snapshot_name(name: &str) -> bool {
    let Some(rest) = name
        .strip_prefix("snap-")
        .and_then(|r| r.strip_suffix(".idx"))
    else {
        return false;
    };
    let Some((generation, txid)) = rest.split_once('-') else {
        return false;
    };
    let (Ok(generation), Ok(txid)) = (generation.parse::<u64>(), txid.parse::<u64>()) else {
        return false;
    };
    crate::snapshot::snapshot_name(generation, txid) == name
}

/// Parsed `MANIFEST` contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// On-disk format version.
    pub format_version: u32,
    /// Database generation; changes when the segment set is rewritten
    /// wholesale (compaction, a later slice).
    pub generation: u64,
    /// Segment file names in replay order.
    pub segments: Vec<String>,
    /// Index snapshot file name, if one is recorded.
    pub snapshot: Option<String>,
    /// Segment files scheduled for deletion whose removal failed or is
    /// deferred (e.g. held open in another process); retried on the
    /// next compaction or open and dropped from the list on success.
    pub trash: Vec<String>,
}

impl Manifest {
    /// A fresh manifest for a new database directory.
    #[must_use]
    pub fn fresh(first_segment: String) -> Self {
        Self {
            format_version: FORMAT_VERSION,
            generation: 1,
            segments: vec![first_segment],
            snapshot: None,
            trash: Vec::new(),
        }
    }

    /// Load `MANIFEST` from `dir`; `Ok(None)` when no manifest exists yet.
    pub fn load(dir: &Path) -> Result<Option<Self>> {
        let path = dir.join("MANIFEST");
        let data = match std::fs::read(&path) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::Io(e)),
        };
        Self::parse(&data).map(Some)
    }

    /// Atomically store this manifest in `dir`.
    pub fn store(&self, dir: &Path, hook: Option<&dyn IoHook>) -> Result<()> {
        write_atomic(dir, "MANIFEST", &self.encode(), hook)
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64);
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&self.format_version.to_le_bytes());
        out.extend_from_slice(&self.generation.to_le_bytes());
        match &self.snapshot {
            None => out.push(0),
            Some(name) => {
                out.push(1);
                encode_u64(name.len() as u64, &mut out);
                out.extend_from_slice(name.as_bytes());
            }
        }
        encode_u64(self.segments.len() as u64, &mut out);
        for name in &self.segments {
            encode_u64(name.len() as u64, &mut out);
            out.extend_from_slice(name.as_bytes());
        }
        encode_u64(self.trash.len() as u64, &mut out);
        for name in &self.trash {
            encode_u64(name.len() as u64, &mut out);
            out.extend_from_slice(name.as_bytes());
        }
        let crc = crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    fn parse(data: &[u8]) -> Result<Self> {
        let corrupt = || Error::Corruption {
            segment: "MANIFEST".into(),
            offset: 0,
        };
        if data.len() < MAGIC.len() + 4 + 8 + 1 + 4 {
            return Err(corrupt());
        }
        let (body, crc_bytes) = data.split_at(data.len() - 4);
        let stored_crc = u32::from_le_bytes(crc_bytes.try_into().unwrap_or_default());
        if crc32c(body) != stored_crc {
            return Err(corrupt());
        }
        if body[..4] != MAGIC {
            return Err(corrupt());
        }
        let format_version = u32::from_le_bytes(body[4..8].try_into().unwrap_or_default());
        if format_version != FORMAT_VERSION {
            return Err(Error::Codec(format!(
                "unsupported format version {format_version}"
            )));
        }
        let generation = u64::from_le_bytes(body[8..16].try_into().unwrap_or_default());
        let mut pos = 16usize;
        let snapshot = match body.get(pos) {
            Some(0) => {
                pos += 1;
                None
            }
            Some(1) => {
                pos += 1;
                Some(read_name(body, &mut pos).ok_or_else(corrupt)?)
            }
            _ => return Err(corrupt()),
        };
        let seg_count = decode_u64(body, &mut pos).map_err(|_| corrupt())?;
        let mut segments = Vec::new();
        for _ in 0..seg_count {
            segments.push(read_name(body, &mut pos).ok_or_else(corrupt)?);
        }
        // Pre-trash manifests end here; newer ones carry a trash list.
        let mut trash = Vec::new();
        if pos < body.len() {
            let trash_count = decode_u64(body, &mut pos).map_err(|_| corrupt())?;
            for _ in 0..trash_count {
                trash.push(read_name(body, &mut pos).ok_or_else(corrupt)?);
            }
        }
        if pos != body.len() {
            return Err(corrupt());
        }
        // DB-10: every name that will be joined onto the db directory
        // must be a canonical file name for this format. A crafted
        // CRC-valid manifest (e.g. trash entry `../victim`) is
        // corruption, never a path to follow outside `dir`.
        if snapshot.as_ref().is_some_and(|n| !valid_snapshot_name(n))
            || segments.iter().any(|n| !valid_segment_name(n))
            || trash.iter().any(|n| !valid_segment_name(n))
        {
            return Err(corrupt());
        }
        Ok(Self {
            format_version,
            generation,
            segments,
            snapshot,
            trash,
        })
    }
}

fn read_name(data: &[u8], pos: &mut usize) -> Option<String> {
    let len = usize::try_from(decode_u64(data, pos).ok()?).ok()?;
    let end = pos.checked_add(len)?;
    let bytes = data.get(*pos..end)?;
    *pos = end;
    String::from_utf8(bytes.to_vec()).ok()
}
