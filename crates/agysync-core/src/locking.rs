use crate::config::AppPaths;
use crate::error::{AgySyncError, Result};
use fs2::FileExt;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

/// Cross-platform exclusive filesystem lock (`LockFileEx` on Windows, `flock` on Unix)
/// protecting Vault mutations, manifest updates, and Git operations from concurrent runs.
#[derive(Debug)]
pub struct SyncLock {
    file: File,
    path: PathBuf,
}

impl SyncLock {
    /// Attempt to acquire the exclusive lock immediately without blocking.
    pub fn try_acquire(paths: &AppPaths) -> Result<Self> {
        paths.ensure_agysync_dir()?;
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&paths.lock_file)
            .map_err(|e| AgySyncError::io_path(&paths.lock_file, e))?;

        file.try_lock_exclusive()
            .map_err(|_| AgySyncError::LockBusy(paths.lock_file.clone()))?;

        // Best-effort diagnostic metadata inside lockfile.
        let _ = file.set_len(0);
        let _ = writeln!(file, "pid={}", std::process::id());
        let _ = file.flush();

        Ok(Self {
            file,
            path: paths.lock_file.clone(),
        })
    }

    /// Retry acquiring the lock up to `timeout` before returning `AgySyncError::LockBusy`.
    pub fn acquire_with_timeout(paths: &AppPaths, timeout: Duration) -> Result<Self> {
        let start = Instant::now();
        loop {
            match Self::try_acquire(paths) {
                Ok(lock) => return Ok(lock),
                Err(AgySyncError::LockBusy(_)) if start.elapsed() < timeout => {
                    thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }
}

impl Drop for SyncLock {
    fn drop(&mut self) {
        // Never unlink the lockfile on drop: unlinking allows a second process to lock the
        // orphaned inode while a third creates and locks a brand-new inode at the same path.
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn exclusive_lock_blocks_second_holder_and_releases_on_drop() {
        let dir = TempDir::new().unwrap();
        let paths = AppPaths::from_roots(
            dir.path().join("home"),
            dir.path().join("home/.gemini"),
            dir.path().join("home/.agysync"),
        );

        let lock1 = SyncLock::try_acquire(&paths).unwrap();
        let err = SyncLock::try_acquire(&paths).unwrap_err();
        assert!(matches!(err, AgySyncError::LockBusy(_)));

        drop(lock1);

        let lock2 = SyncLock::try_acquire(&paths).unwrap();
        assert_eq!(lock2.path(), &paths.lock_file);
    }
}
