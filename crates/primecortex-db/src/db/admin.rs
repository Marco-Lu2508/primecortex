//! Administrative operations: flush, backup, and the (not yet
//! implemented) snapshot/compact entry points.

use std::fs::File;
use std::path::Path;

use super::{Db, catch_up};
use crate::error::{Error, Result};
use crate::lock::{ExclusiveLock, SharedLock};
use crate::manifest::sync_dir;

impl Db {
    /// Sync the active segment (and directory) to disk. This is the
    /// durability point for `Durability::Normal` handles.
    pub fn flush(&self) -> Result<()> {
        let _admin = self.shared.lock_admin();
        let _gate = self.shared.lock_gate();
        let _file_lock = ExclusiveLock::acquire(&self.shared.lock_file)?;
        let active = {
            let mut group = self.shared.lock_group();
            let mut inner = self.shared.lock_state_write();
            catch_up::catch_up_inner(&self.shared, &mut inner, &mut group)?;
            inner
                .manifest
                .segments
                .last()
                .cloned()
                .ok_or_else(|| Error::Codec("database has no segments".into()))?
        };
        let path = self.shared.dir.join(&active);
        if let Some(hook) = self.shared.hook() {
            hook.on_sync(&path)?;
        }
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)?
            .sync_all()?;
        sync_dir(&self.shared.dir)
    }

    /// Consistent copy of the whole database into `target_dir` (which
    /// must not already contain a `MANIFEST`). Taken under a shared file
    /// lock plus the in-process admin lock, so no writer in any process
    /// appends while files are copied; the manifest is copied last.
    pub fn backup_to(&self, target_dir: impl AsRef<Path>) -> Result<()> {
        let target = target_dir.as_ref();
        let _admin = self.shared.lock_admin();
        let _gate = self.shared.lock_gate();
        let _shared_lock = SharedLock::acquire(&self.shared.lock_file)?;
        let (segments, snapshot) = {
            let mut group = self.shared.lock_group();
            let mut inner = self.shared.lock_state_write();
            catch_up::catch_up_inner(&self.shared, &mut inner, &mut group)?;
            (
                inner.manifest.segments.clone(),
                inner.manifest.snapshot.clone(),
            )
        };
        std::fs::create_dir_all(target)?;
        if target.join("MANIFEST").exists() {
            return Err(Error::Codec(
                "backup target already contains a MANIFEST".into(),
            ));
        }
        let mut files: Vec<String> = segments;
        if let Some(snapshot) = &snapshot
            && self.shared.dir.join(snapshot).exists()
        {
            files.push(snapshot.clone());
        }
        for name in &files {
            std::fs::copy(self.shared.dir.join(name), target.join(name))?;
            File::open(target.join(name))?.sync_all()?;
        }
        std::fs::copy(self.shared.dir.join("MANIFEST"), target.join("MANIFEST"))?;
        File::open(target.join("MANIFEST"))?.sync_all()?;
        sync_dir(target)
    }

    /// Write an index snapshot. Not yet implemented (later slice);
    /// returns [`Error::Unsupported`] rather than faking a snapshot.
    pub fn snapshot(&self) -> Result<()> {
        Err(Error::Unsupported(
            "index snapshots land in a later slice".into(),
        ))
    }

    /// Compact the log. Not yet implemented (later slice); returns
    /// [`Error::Unsupported`] rather than faking compaction.
    pub fn compact(&self) -> Result<()> {
        Err(Error::Unsupported(
            "compaction lands in a later slice".into(),
        ))
    }
}
