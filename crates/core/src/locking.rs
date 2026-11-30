//! cswap's own cross-process lock. Ports `locking.py`.
//!
//! An exclusive advisory lock on a file: `flock` on POSIX, `LockFileEx` on
//! Windows (through `std::fs::File::try_lock`). Python cswap takes the same
//! file with `flock`, and on Windows with `msvcrt.locking` on byte 0, which the
//! whole-file `LockFileEx` range overlaps, so the two versions exclude each
//! other while both are installed. The lock file is never deleted.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::{Env, Error, Result};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(100);

/// A held lock; released on drop.
#[derive(Debug)]
pub struct FileLock {
    file: File,
    path: PathBuf,
}

impl FileLock {
    /// Wait up to `timeout` for the lock. `Ok(None)` when it stayed held.
    /// A zero timeout tries once.
    pub fn acquire(env: &Env, path: &Path, timeout: Duration) -> Result<Option<FileLock>> {
        if let Some(parent) = path.parent() {
            env.check_write(parent)?;
            std::fs::create_dir_all(parent)?;
        }
        env.check_write(path)?;
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        let start = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => {
                    return Ok(Some(FileLock {
                        file,
                        path: path.to_path_buf(),
                    }));
                }
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
            }
            let elapsed = start.elapsed();
            if elapsed > timeout || timeout.is_zero() {
                return Ok(None);
            }
            // Clamped to what is left, so `timeout` bounds the call.
            std::thread::sleep(POLL.min(timeout - elapsed));
        }
    }

    /// [`FileLock::acquire`], with a held lock reported as [`Error::Lock`].
    pub fn hold(env: &Env, path: &Path, timeout: Duration) -> Result<FileLock> {
        Self::acquire(env, path, timeout)?.ok_or_else(|| {
            Error::Lock("Failed to acquire lock - another instance may be running".into())
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Platform;

    #[test]
    fn second_holder_waits_then_gets_it_after_release() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        let path = tmp.path().join("store/.lock");
        let first = FileLock::acquire(&env, &path, Duration::ZERO).unwrap();
        assert!(first.is_some(), "parent dir is created");
        let t0 = Instant::now();
        let second = FileLock::acquire(&env, &path, Duration::from_millis(250)).unwrap();
        assert!(second.is_none());
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "timeout bounds the wait"
        );
        assert!(matches!(
            FileLock::hold(&env, &path, Duration::ZERO),
            Err(Error::Lock(_))
        ));
        drop(first);
        assert!(
            FileLock::acquire(&env, &path, Duration::ZERO)
                .unwrap()
                .is_some()
        );
        assert!(path.exists(), "the lock file is kept");
    }

    #[test]
    fn refuses_a_lock_outside_the_sandbox() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        let other = tempfile::tempdir().unwrap();
        assert!(FileLock::acquire(&env, &other.path().join(".lock"), Duration::ZERO).is_err());
    }
}
