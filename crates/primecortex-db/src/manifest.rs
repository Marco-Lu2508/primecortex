//! `MANIFEST` file: format version, generation, segment list, snapshot
//! name. Binary layout (little-endian, CRC-32C trailer over all preceding
//! bytes): `magic "CDBM" | format_version u32 | generation u64 |
//! snapshot_flag u8 [len varint | name] | segment_count varint |
//! (len varint | name)* | crc32c u32`.
//!
//! Writes are atomic: tmp file + `sync_all` + rename + directory fsync.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::codec::crc::crc32c;
use crate::codec::varint::{decode_u64, encode_u64};
use crate::error::{Error, Result};
use crate::options::{IoHook, FORMAT_VERSION};

const MAGIC: [u8; 4] = *b"CDBM";
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Fsync a directory so a rename inside it survives a crash (Unix).
/// No-op on platforms without directory handles.
pub fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()?;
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
        let mut tmp = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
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
        if pos != body.len() {
            return Err(corrupt());
        }
        Ok(Self {
            format_version,
            generation,
            segments,
            snapshot,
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
