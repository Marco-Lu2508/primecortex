//! Timing and measurement plumbing: per-repeat result rows (JSONL),
//! wall/CPU windows, peak RSS (`VmHWM`, Linux), load average and
//! on-disk byte deltas (whole db dir and SQLite `-wal`).

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{Value, json};

/// One timed repeat, as transcribed into `results/*.jsonl` and the
/// `docs/BENCHMARKS.md` tables.
#[derive(Debug, Clone)]
pub struct Row {
    /// Matrix row id, e.g. `single_put`, `bulk_tx`, `point_get`.
    pub row: String,
    /// `cortexdb` or `sqlite`.
    pub engine: String,
    /// Variant label (`full`, `normal`, `FULL-default`, ...).
    pub variant: String,
    /// Value size in bytes (0 when not applicable).
    pub value_size: usize,
    /// Interleaved repeat index.
    pub repeat: u32,
    /// Operations in the timed window.
    pub ops: u64,
    /// Wall time of the timed window.
    pub elapsed_ms: f64,
    /// p50 per-op latency (rows that time per op).
    pub p50_ms: Option<f64>,
    /// p99 per-op latency (rows that time per op).
    pub p99_ms: Option<f64>,
    /// CPU ticks consumed in the window (utime+stime delta).
    pub cpu_ticks: u64,
    /// Peak RSS so far (`VmHWM` kB, Linux-only; 0 elsewhere).
    pub vmhwm_kb: u64,
    /// Db dir byte delta over the window (all files).
    pub dir_bytes_delta: i64,
    /// SQLite `-wal` byte delta over the window (0 for CortexDB).
    pub wal_bytes_delta: i64,
    /// 1-minute load average at window start.
    pub load1: f64,
    /// Extra measured facts (counts, overlaps, finals).
    pub extra: Value,
}

impl Row {
    /// `ops/s` derived from the window (0 when the window is empty).
    #[must_use]
    pub fn ops_per_s(&self) -> f64 {
        if self.elapsed_ms <= 0.0 {
            return 0.0;
        }
        self.ops as f64 / (self.elapsed_ms / 1000.0)
    }

    /// Median `ms/op` derived from ops and the window.
    #[must_use]
    pub fn ms_per_op(&self) -> f64 {
        if self.ops == 0 {
            return 0.0;
        }
        self.elapsed_ms / self.ops as f64
    }

    /// Serialize as one JSON object (JSONL line).
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "row": self.row,
            "engine": self.engine,
            "variant": self.variant,
            "value_size": self.value_size,
            "repeat": self.repeat,
            "ops": self.ops,
            "elapsed_ms": self.elapsed_ms,
            "ops_per_s": self.ops_per_s(),
            "ms_per_op": self.ms_per_op(),
            "p50_ms": self.p50_ms,
            "p99_ms": self.p99_ms,
            "cpu_ticks": self.cpu_ticks,
            "vmhwm_kb": self.vmhwm_kb,
            "dir_bytes_delta": self.dir_bytes_delta,
            "wal_bytes_delta": self.wal_bytes_delta,
            "load1": self.load1,
            "extra": self.extra,
        })
    }
}

/// Median of a non-empty slice (0.0 when empty).
#[must_use]
pub fn median(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) / 2.0
    }
}

/// Percentile (nearest-rank) of per-op latencies in milliseconds.
#[must_use]
pub fn percentile_ms(latencies: &[std::time::Duration], pct: f64) -> f64 {
    if latencies.is_empty() {
        return 0.0;
    }
    let mut sorted: Vec<f64> = latencies.iter().map(|d| d.as_secs_f64() * 1000.0).collect();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let rank = (pct / 100.0 * sorted.len() as f64).ceil() as usize;
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}

/// Total bytes of all regular files under `dir` (recursive).
#[must_use]
pub fn dir_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match std::fs::metadata(&path) {
                Ok(meta) if meta.is_dir() => stack.push(path),
                Ok(meta) if meta.is_file() => total += meta.len(),
                _ => {}
            }
        }
    }
    total
}

/// Byte size of `dir/<name>` (0 when absent).
#[must_use]
pub fn file_bytes(dir: &Path, name: &str) -> u64 {
    std::fs::metadata(dir.join(name))
        .map(|m| m.len())
        .unwrap_or(0)
}

/// utime+stime ticks of this process (`/proc/self/stat`, Linux).
#[must_use]
pub fn cpu_ticks() -> u64 {
    let Ok(text) = std::fs::read_to_string("/proc/self/stat") else {
        return 0;
    };
    let Some((_, rest)) = text.rsplit_once(')') else {
        return 0;
    };
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // rest[0] is field 3 (state); utime is field 14, stime field 15.
    let parse = |idx: usize| {
        fields
            .get(idx)
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
    };
    parse(11) + parse(12)
}

/// Peak RSS in kB (`VmHWM` in `/proc/self/status`, Linux-only).
#[must_use]
pub fn vmhwm_kb() -> u64 {
    let Ok(text) = std::fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            return rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    0
}

/// 1-minute load average from `/proc/loadavg` (0 when unavailable).
#[must_use]
pub fn load1() -> f64 {
    let Ok(text) = std::fs::read_to_string("/proc/loadavg") else {
        return 0.0;
    };
    text.split_whitespace()
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0)
}

/// A timed window over one db dir: captures start instant, CPU ticks,
/// dir/`-wal` sizes and load; finishes into a [`Row`] skeleton.
#[derive(Debug)]
pub struct Window {
    start: Instant,
    cpu_start: u64,
    dir_start: u64,
    wal_start: u64,
    load1_start: f64,
    dir: PathBuf,
    wal_name: String,
}

impl Window {
    /// Open a window over `dir` (plus `dir/wal_name` tracked separately).
    pub fn open(dir: &Path, wal_name: &str) -> Self {
        Self {
            start: Instant::now(),
            cpu_start: cpu_ticks(),
            dir_start: dir_bytes(dir),
            wal_start: file_bytes(dir, wal_name),
            load1_start: load1(),
            dir: dir.to_path_buf(),
            wal_name: wal_name.to_string(),
        }
    }

    /// Elapsed wall milliseconds so far.
    #[must_use]
    pub fn elapsed_ms(&self) -> f64 {
        self.start.elapsed().as_secs_f64() * 1000.0
    }

    /// Finish the window into a [`Row`] for `ops` operations.
    #[must_use]
    #[allow(clippy::too_many_arguments)] // one call site shape per bench row
    pub fn finish(
        self,
        row: &str,
        engine: &str,
        variant: &str,
        value_size: usize,
        repeat: u32,
        ops: u64,
        latencies: Option<&[std::time::Duration]>,
        extra: Value,
    ) -> Row {
        let p50_ms = latencies.map(|l| percentile_ms(l, 50.0));
        let p99_ms = latencies.map(|l| percentile_ms(l, 99.0));
        Row {
            row: row.to_string(),
            engine: engine.to_string(),
            variant: variant.to_string(),
            value_size,
            repeat,
            ops,
            elapsed_ms: self.elapsed_ms(),
            p50_ms,
            p99_ms,
            cpu_ticks: cpu_ticks().saturating_sub(self.cpu_start),
            vmhwm_kb: vmhwm_kb(),
            dir_bytes_delta: dir_bytes(&self.dir) as i64 - self.dir_start as i64,
            wal_bytes_delta: file_bytes(&self.dir, &self.wal_name) as i64 - self.wal_start as i64,
            load1: self.load1_start,
            extra,
        }
    }
}

/// Append one JSONL line to `path` (creating parent dirs).
pub fn append_jsonl(path: &Path, value: &Value) -> crate::BenchResult<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(line.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn median_and_percentiles() {
        assert_eq!(median(&[]), 0.0);
        assert_eq!(median(&[3.0, 1.0, 2.0]), 2.0);
        assert_eq!(median(&[1.0, 2.0, 3.0, 4.0]), 2.5);
        let lat: Vec<Duration> = (1..=100u64).map(Duration::from_millis).collect();
        assert_eq!(percentile_ms(&lat, 50.0), 50.0);
        assert_eq!(percentile_ms(&lat, 99.0), 99.0);
        assert_eq!(percentile_ms(&[], 50.0), 0.0);
    }

    #[test]
    fn row_derivations() {
        let row = Row {
            row: "r".into(),
            engine: "e".into(),
            variant: "v".into(),
            value_size: 20,
            repeat: 0,
            ops: 2_000,
            elapsed_ms: 500.0,
            p50_ms: None,
            p99_ms: None,
            cpu_ticks: 1,
            vmhwm_kb: 2,
            dir_bytes_delta: 3,
            wal_bytes_delta: 4,
            load1: 0.5,
            extra: json!({}),
        };
        assert_eq!(row.ops_per_s(), 4_000.0);
        assert_eq!(row.ms_per_op(), 0.25);
        assert_eq!(row.to_json()["ops"], 2_000);
    }
}
