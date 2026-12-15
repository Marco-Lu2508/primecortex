//! Inter-process locking on the `LOCK` file via `std::fs::File::lock`
//! (stable since Rust 1.89; `flock` on Unix, `LockFileEx` on Windows).
//! No unsafe code.

use std::fs::File;

use crate::error::Result;

/// RAII guard for an exclusive `LOCK` acquisition. Unlocks on drop.
pub struct ExclusiveLock<'a>(&'a File);

impl<'a> ExclusiveLock<'a> {
    /// Acquire the exclusive lock (blocks until available).
    pub fn acquire(file: &'a File) -> Result<Self> {
        file.lock()?;
        Ok(Self(file))
    }
}

impl Drop for ExclusiveLock<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// RAII guard for a shared `LOCK` acquisition. Unlocks on drop.
pub struct SharedLock<'a>(&'a File);

impl<'a> SharedLock<'a> {
    /// Acquire the shared lock (blocks until no exclusive holder remains).
    pub fn acquire(file: &'a File) -> Result<Self> {
        file.lock_shared()?;
        Ok(Self(file))
    }
}

impl Drop for SharedLock<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
