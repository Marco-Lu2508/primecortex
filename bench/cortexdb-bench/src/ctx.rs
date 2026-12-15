//! Shared bench-run context: a scratch root under the system temp
//! dir, unique fresh db dirs per repeat, and the collected rows.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::metrics::Row;

/// Everything one full matrix run needs.
#[derive(Debug)]
pub struct Ctx {
    /// Scratch root; removed by the caller when the run ends.
    pub base: PathBuf,
    /// Timed repeats in execution order.
    pub rows: Vec<Row>,
    counter: AtomicU64,
}

impl Ctx {
    /// Create a context rooted at `base` (cleared first).
    pub fn new(base: &Path) -> crate::BenchResult<Self> {
        let _ = std::fs::remove_dir_all(base);
        std::fs::create_dir_all(base)?;
        Ok(Self {
            base: base.to_path_buf(),
            rows: Vec::new(),
            counter: AtomicU64::new(0),
        })
    }

    /// A fresh, empty db dir for one repeat (`base/<tag>-<n>`).
    pub fn fresh_dir(&self, tag: &str) -> PathBuf {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        self.base.join(format!("{tag}-{n}"))
    }

    /// Record one finished repeat and echo a one-line summary.
    pub fn push(&mut self, row: Row) {
        println!(
            "[{:>9}] {:<9} {:<16} size={:<6} rep={} ops={} {:.1} ms ({:.0} ops/s) load1={:.2}",
            row.row,
            row.engine,
            row.variant,
            row.value_size,
            row.repeat,
            row.ops,
            row.elapsed_ms,
            row.ops_per_s(),
            row.load1,
        );
        self.rows.push(row);
    }

    /// Remove the scratch root (best effort).
    pub fn cleanup(&self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// Repeats per matrix row (spec: at least 3, interleaved ABAB).
pub const REPEATS: u32 = 3;

/// True when `repeat` should run the first engine second (ABAB/BABA
/// alternation so slow drift does not favour one engine).
#[must_use]
pub fn swap_order(repeat: u32) -> bool {
    repeat % 2 == 1
}

/// Append one JSONL line to `path` (creating parent dirs).
pub fn append_jsonl(path: &Path, value: &serde_json::Value) -> crate::BenchResult<()> {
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
