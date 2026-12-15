//! Full-log verification (`Db::verify`): frame-scan every segment
//! (ignoring hint files and snapshots) and report the first
//! corruption, without modifying anything on disk.

use super::{Db, catch_up};
use crate::error::Result;
use crate::lock::SharedLock;
use crate::segment::{ScanEnd, scan_frames};

/// First corruption found by [`Db::verify`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyCorruption {
    /// Segment file name containing the bad frame.
    pub segment: String,
    /// Absolute offset of the bad frame within the segment.
    pub offset: u64,
}

/// Outcome of a full verification scan ([`Db::verify`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VerifyReport {
    /// Segments scanned (including the corrupt one, if any).
    pub segments_scanned: usize,
    /// Frames fully validated before any corruption (a frame
    /// counts only when its CRC checks and txids stay strictly
    /// increasing within its segment; selective compaction puts
    /// fresh txids ahead of older unselected segments, so order
    /// across segment boundaries is not required — DB-2).
    pub frames_checked: u64,
    /// Validated logical bytes: validated length of every clean
    /// segment (past its last frame; preallocated zero tails are
    /// not counted) plus, for a corrupt segment, the offset of its
    /// first bad frame.
    pub bytes_checked: u64,
    /// First corruption found, if any. A torn tail (e.g. from a
    /// crashed writer on the active segment) counts as
    /// corruption here: verification is strict and every byte
    /// must parse. Use a repair open to truncate instead.
    pub first_corruption: Option<VerifyCorruption>,
}

impl Db {
    /// Scan every segment frame by frame (CRC-checked, txids
    /// strictly increasing within each segment) ignoring hint
    /// files and snapshots,
    /// and report the first corruption. Read-only: nothing is
    /// truncated or rewritten (contrast a repair-mode open).
    ///
    /// Takes admin + writer-gate + shared file locks for the
    /// scan, so writers in any process pause while it runs; on
    /// a large database prefer running it between phases rather
    /// than on a hot writer. Normal open stays lazy (hint-covered
    /// damage surfaces at read time); this is the diagnostic
    /// that finds such damage without reading every key.
    pub fn verify(&self) -> Result<VerifyReport> {
        let _admin = self.shared.lock_admin();
        let _gate = self.shared.lock_gate();
        let _shared_lock = SharedLock::acquire(&self.shared.lock_file)?;
        let segments = {
            let mut group = self.shared.lock_group();
            let mut inner = self.shared.lock_state_write();
            catch_up::catch_up_inner(&self.shared, &mut inner, &mut group)?;
            inner.manifest.segments.clone()
        };
        let mut report = VerifyReport::default();
        for name in &segments {
            report.segments_scanned += 1;
            let outcome = scan_frames(&self.shared.dir.join(name), 0)?;
            let mut bad_at: Option<u64> = None;
            // DB-2: txid order is per-segment; a selective-compaction
            // block carries fresh txids ahead of older segments.
            let mut prev_txid: u64 = 0;
            for frame in &outcome.frames {
                if frame.txid <= prev_txid {
                    bad_at = Some(frame.offset);
                    break;
                }
                prev_txid = frame.txid;
                report.frames_checked += 1;
            }
            match outcome.end {
                ScanEnd::Eof if bad_at.is_none() => {
                    report.bytes_checked += outcome.valid_len;
                }
                ScanEnd::Eof => {
                    let at = bad_at.unwrap_or(outcome.file_len);
                    report.bytes_checked += at;
                    report.first_corruption = Some(VerifyCorruption {
                        segment: name.clone(),
                        offset: at,
                    });
                    return Ok(report);
                }
                ScanEnd::TornTail { at } | ScanEnd::Corrupt { at } => {
                    let at = bad_at.unwrap_or(at);
                    report.bytes_checked += at;
                    report.first_corruption = Some(VerifyCorruption {
                        segment: name.clone(),
                        offset: at,
                    });
                    return Ok(report);
                }
            }
        }
        Ok(report)
    }
}
