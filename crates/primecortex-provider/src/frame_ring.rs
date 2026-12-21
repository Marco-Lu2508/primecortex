//! Bounded CDP screencast frame-diff ring buffer (#10).
//!
//! Tracks recent frame fingerprints and local visual/DOM stability without
//! keeping unbounded raw video buffers in memory.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;

/// Compact metadata describing one captured frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameMeta {
    pub seq: u64,
    pub ts_ms: u64,
    pub width: u32,
    pub height: u32,
    pub byte_len: usize,
    pub sha256_prefix: String,
    pub changed_from_prev: bool,
}

fn short_hash(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(16);
    for b in digest.iter().take(8) {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Fixed-capacity ring buffer of recent screencast frame summaries.
#[derive(Debug, Clone)]
pub struct FrameRingBuffer {
    cap: usize,
    next_seq: u64,
    frames: VecDeque<FrameMeta>,
}

impl FrameRingBuffer {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            cap: capacity.max(1),
            next_seq: 1,
            frames: VecDeque::new(),
        }
    }

    /// Push a raw frame slice and return its compact [`FrameMeta`].
    pub fn push_frame(&mut self, ts_ms: u64, width: u32, height: u32, bytes: &[u8]) -> FrameMeta {
        let prefix = short_hash(bytes);
        let changed_from_prev = self
            .frames
            .back()
            .is_none_or(|prev| prev.sha256_prefix != prefix);
        let meta = FrameMeta {
            seq: self.next_seq,
            ts_ms,
            width,
            height,
            byte_len: bytes.len(),
            sha256_prefix: prefix,
            changed_from_prev,
        };
        self.next_seq += 1;
        if self.frames.len() >= self.cap {
            self.frames.pop_front();
        }
        self.frames.push_back(meta.clone());
        meta
    }

    /// Returns `true` when the last changed frame is at least `stable_ms` old.
    #[must_use]
    pub fn is_settled(&self, now_ms: u64, stable_ms: u64) -> bool {
        let Some(last_change) = self.frames.iter().rev().find(|f| f.changed_from_prev) else {
            return false;
        };
        now_ms.saturating_sub(last_change.ts_ms) >= stable_ms
    }

    /// Frames strictly newer than `seq` that actually changed.
    #[must_use]
    pub fn changed_since(&self, seq: u64) -> Vec<FrameMeta> {
        self.frames
            .iter()
            .filter(|f| f.seq > seq && f.changed_from_prev)
            .cloned()
            .collect()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_diffs_settle_window_and_caps_buffer() {
        let mut ring = FrameRingBuffer::new(3);
        let f1 = ring.push_frame(100, 1280, 720, b"frame-a");
        let f2 = ring.push_frame(200, 1280, 720, b"frame-a");
        assert!(f1.changed_from_prev);
        assert!(!f2.changed_from_prev);
        assert!(!ring.is_settled(300, 250));
        assert!(ring.is_settled(400, 250));

        ring.push_frame(500, 1280, 720, b"frame-b");
        ring.push_frame(600, 1280, 720, b"frame-c");
        assert_eq!(ring.len(), 3);
        assert_eq!(ring.changed_since(1).len(), 2);
    }
}
