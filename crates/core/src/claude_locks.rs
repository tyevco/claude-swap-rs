//! Cooperate with Claude Code's own advisory locks while changing its files.
//! Ports `claude_locks.py`.
//!
//! Claude Code guards its OAuth token refresh with the npm `proper-lockfile`
//! package, and its `~/.claude.json` writes with the same mechanism on the
//! config file. The protocol, verified against the Claude Code 2.1.218 bundle:
//!
//! - The lock is a **directory**; `mkdir` atomicity is the mutex.
//! - The refresh takes **two** locks, in order: `<config home>/.oauth_refresh.lock`,
//!   then the legacy `<config home>.lock` (`~/.claude.lock`). Both run
//!   `stale: 60000, update: 5000`: stale only past 60 s, touched every 5 s. On a
//!   contended legacy lock Claude Code releases the primary and retries.
//! - The config lock (`~/.claude.json.lock`) is stale after 10 s.
//! - Claude Code retries a held credential lock 5 times with 1-2 s sleeps, so
//!   holding it briefly is cooperative.
//!
//! Holding these while swapping credentials closes the one real race with a
//! running Claude Code: its refresh reads, refreshes over the network and saves
//! under both credential locks, so a swap inside that window would be
//! overwritten by the refreshed old-account token. Under the lock, Claude
//! Code's double-checked re-read sees the swapped credential and aborts.
//!
//! References (2.1.218): the `uKi` lock-options helper (`lockfilePath:
//! join(dir, ".oauth_refresh.lock"), stale: 60000, update: 5000`) and `CKi`
//! (dual acquisition, `tengu_oauth_refresh_legacy_lock_contended`).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use crate::paths::{claude_config_home, global_config_path};
use crate::{Env, Error, Result};

/// A credential lock younger than this belongs to a live holder and is never
/// stolen: the holder's toucher may stall well past 10 s (suspend, a blocked
/// event loop) while it still owns the lock.
pub const CREDENTIALS_STALENESS: Duration = Duration::from_secs(60);
/// The config lock keeps proper-lockfile's defaults: stale after 10 s.
pub const CONFIG_STALENESS: Duration = Duration::from_secs(10);
/// A little faster than Claude Code's 5 s, for margin.
pub const TOUCH_INTERVAL: Duration = Duration::from_secs(3);
/// Per lock. Claude Code holds the credential lock for one token round trip and
/// the config lock for a local read-modify-write; 9 s outlasts both. The
/// credential pair is two locks, so its worst case is about twice this.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(9);
const DECLINE_BACKOFF: Duration = Duration::from_millis(50);
/// Stale takeovers are serialised through this sibling directory and re-check
/// staleness inside it, so two waiters that saw the same dead holder cannot
/// both remove it (the second would remove the first's fresh lock). Claude Code
/// never looks at it.
pub const TAKEOVER_SUFFIX: &str = ".takeover";
/// Held for one stat and rmdir; older than this, its holder died mid-takeover.
pub const TAKEOVER_STALENESS: Duration = Duration::from_secs(5);

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

/// The legacy credential lock, `~/.claude.lock`. Claude Code still takes it.
pub fn credentials_lock_dir(env: &Env) -> PathBuf {
    with_suffix(&claude_config_home(env), ".lock")
}

/// Claude Code's primary OAuth refresh lock (2.1.218+).
pub fn oauth_refresh_lock_dir(env: &Env) -> PathBuf {
    claude_config_home(env).join(".oauth_refresh.lock")
}

/// The lock guarding the global config file, `~/.claude.json.lock`.
pub fn config_lock_dir(env: &Env) -> PathBuf {
    with_suffix(&global_config_path(env), ".lock")
}

fn age(path: &Path, follow: bool) -> io::Result<Duration> {
    let meta = if follow {
        std::fs::metadata(path)?
    } else {
        std::fs::symlink_metadata(path)?
    };
    Ok(SystemTime::now()
        .duration_since(meta.modified()?)
        .unwrap_or(Duration::ZERO))
}

/// Sleep at most what is left of the budget, never past the deadline.
fn nap(want: Duration, start: Instant, timeout: Duration) {
    let left = timeout.saturating_sub(start.elapsed());
    if !left.is_zero() {
        std::thread::sleep(want.min(left));
    }
}

/// 0.25-0.5 s, jittered without an RNG dependency.
fn jitter() -> Duration {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    Duration::from_millis(250 + u64::from(nanos % 250))
}

/// Remove `lock_dir` if it is still stale, under the takeover directory.
/// `false` means another waiter is mid-takeover, the lock was already gone or
/// retaken, or it cannot be removed.
fn remove_if_still_stale(lock_dir: &Path, staleness: Duration) -> bool {
    let takeover = with_suffix(lock_dir, TAKEOVER_SUFFIX);
    match std::fs::create_dir(&takeover) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if age(&takeover, false).is_ok_and(|a| a > TAKEOVER_STALENESS) {
                // Its holder died mid-takeover. A file or symlink there is not ours to keep.
                let _ = std::fs::remove_dir(&takeover).or_else(|_| std::fs::remove_file(&takeover));
            }
            return false;
        }
        Err(_) => return false,
    }
    // Re-check inside: the waiter before us may have removed the dead lock and
    // taken a fresh one at the same path.
    let removed =
        age(lock_dir, true).is_ok_and(|a| a > staleness) && std::fs::remove_dir(lock_dir).is_ok();
    let _ = std::fs::remove_dir(&takeover);
    removed
}

/// A held proper-lockfile lock. Its mtime is touched while held so other
/// holders don't deem it stale; dropping it stops the toucher and removes it.
#[derive(Debug)]
pub struct ProperLock {
    dir: PathBuf,
    stop: Option<mpsc::Sender<()>>,
    toucher: Option<JoinHandle<()>>,
}

/// Take a proper-lockfile-compatible directory lock, waiting up to `timeout`
/// and taking over a lock whose mtime is older than `staleness`.
pub fn proper_lockfile(
    env: &Env,
    lock_dir: &Path,
    timeout: Duration,
    staleness: Duration,
) -> Result<ProperLock> {
    env.check_write(lock_dir)?;
    if let Some(parent) = lock_dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let start = Instant::now();
    loop {
        match std::fs::create_dir(lock_dir) {
            Ok(()) => break,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        if start.elapsed() > timeout {
            return Err(Error::ClaudeCodeLockTimeout(format!(
                "Could not acquire {} — Claude Code appears to be refreshing credentials. \
                 Retry in a few seconds.",
                lock_dir.file_name().unwrap_or_default().to_string_lossy()
            )));
        }
        match age(lock_dir, true) {
            // A dangling symlink at the lock path answers AlreadyExists to mkdir
            // and NotFound to stat, so back off here too rather than spin.
            Err(_) => nap(DECLINE_BACKOFF, start, timeout),
            Ok(a) if a > staleness => {
                if !remove_if_still_stale(lock_dir, staleness) {
                    nap(DECLINE_BACKOFF, start, timeout);
                }
            }
            Ok(_) => nap(jitter(), start, timeout),
        }
    }
    let (stop, stopped) = mpsc::channel::<()>();
    let dir = lock_dir.to_path_buf();
    let toucher = std::thread::spawn(move || touch_loop(&dir, staleness, stopped));
    Ok(ProperLock {
        dir: lock_dir.to_path_buf(),
        stop: Some(stop),
        toucher: Some(toucher),
    })
}

fn touch_loop(dir: &Path, staleness: Duration, stopped: mpsc::Receiver<()>) {
    let mut warned = false;
    let mut last_ok = Instant::now();
    while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(TOUCH_INTERVAL) {
        match touch_dir(dir) {
            // The warning latch is per freeze, not per hold: a touch that lands
            // ends the episode the warning describes.
            Ok(()) => {
                last_ok = Instant::now();
                warned = false;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            // Transient: stay armed. Warn only once the freeze outlives
            // `staleness`, when a waiter really may take the lock over.
            Err(e) => {
                if !warned && last_ok.elapsed() > staleness {
                    warned = true;
                    log::warn!(
                        "Could not refresh {} ({e}); its mtime stops advancing, so a waiter \
                         may take it over as stale",
                        dir.display()
                    );
                }
            }
        }
    }
}

fn touch_dir(dir: &Path) -> io::Result<()> {
    open_for_times(dir)?.set_modified(SystemTime::now())
}

/// Open a file or directory so its times can be set. Windows opens a
/// directory only with FILE_FLAG_BACKUP_SEMANTICS, and sets times only with
/// FILE_WRITE_ATTRIBUTES.
fn open_for_times(dir: &Path) -> io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_BACKUP_SEMANTICS opens a directory; FILE_WRITE_ATTRIBUTES sets its times.
        opts.custom_flags(0x0200_0000).access_mode(0x100);
    }
    opts.open(dir)
}

impl ProperLock {
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for ProperLock {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.toucher.take() {
            let _ = t.join();
        }
        match std::fs::remove_dir(&self.dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => log::warn!(
                "Lock {} vanished while held (taken over as stale?)",
                self.dir.display()
            ),
            Err(e) => log::warn!("Failed to release lock {}: {e}", self.dir.display()),
        }
    }
}

/// Claude Code's credential-refresh locks, held in its own order.
///
/// Mirroring the pair and the order means a waiting cswap and a waiting Claude
/// Code can never deadlock, and exclusion holds even after Claude Code drops
/// the legacy lock. Both use the 60 s staleness. Fields drop in declaration
/// order, so the legacy lock is released first.
#[derive(Debug)]
pub struct CredentialsLock {
    _legacy: ProperLock,
    _primary: ProperLock,
}

pub fn claude_credentials_lock(env: &Env, timeout: Duration) -> Result<CredentialsLock> {
    let primary = proper_lockfile(
        env,
        &oauth_refresh_lock_dir(env),
        timeout,
        CREDENTIALS_STALENESS,
    )?;
    let legacy = proper_lockfile(
        env,
        &credentials_lock_dir(env),
        timeout,
        CREDENTIALS_STALENESS,
    )?;
    Ok(CredentialsLock {
        _legacy: legacy,
        _primary: primary,
    })
}

/// Claude Code's global-config write lock.
pub fn claude_config_lock(env: &Env, timeout: Duration) -> Result<ProperLock> {
    proper_lockfile(env, &config_lock_dir(env), timeout, CONFIG_STALENESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Platform;

    fn sandbox() -> (tempfile::TempDir, Env) {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        (tmp, env)
    }

    fn backdate(path: &Path, by: Duration) {
        let f = open_for_times(path).unwrap();
        f.set_modified(SystemTime::now() - by).unwrap();
    }

    #[test]
    fn lock_paths_follow_the_config_home() {
        let (_t, env) = sandbox();
        assert_eq!(credentials_lock_dir(&env), env.home.join(".claude.lock"));
        assert_eq!(
            oauth_refresh_lock_dir(&env),
            env.home.join(".claude/.oauth_refresh.lock")
        );
        assert_eq!(config_lock_dir(&env), env.home.join(".claude.json.lock"));
    }

    #[test]
    fn creates_the_directory_and_removes_it_on_release() {
        let (tmp, env) = sandbox();
        let dir = tmp.path().join("x.lock");
        let lock = proper_lockfile(&env, &dir, Duration::from_secs(1), CONFIG_STALENESS).unwrap();
        assert!(dir.is_dir());
        drop(lock);
        assert!(!dir.exists());
    }

    #[test]
    fn a_fresh_lock_held_elsewhere_times_out() {
        let (tmp, env) = sandbox();
        let dir = tmp.path().join("x.lock");
        std::fs::create_dir(&dir).unwrap();
        let t0 = Instant::now();
        let err =
            proper_lockfile(&env, &dir, Duration::from_millis(300), CONFIG_STALENESS).unwrap_err();
        assert!(matches!(err, Error::ClaudeCodeLockTimeout(_)));
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert!(dir.exists(), "a live holder's lock is never removed");
    }

    #[test]
    fn a_stale_lock_is_taken_over() {
        let (tmp, env) = sandbox();
        let dir = tmp.path().join("x.lock");
        std::fs::create_dir(&dir).unwrap();
        backdate(&dir, Duration::from_secs(11));
        let lock = proper_lockfile(&env, &dir, Duration::from_secs(2), CONFIG_STALENESS).unwrap();
        assert!(dir.is_dir());
        assert!(!with_suffix(&dir, TAKEOVER_SUFFIX).exists());
        drop(lock);
    }

    #[test]
    fn a_credential_lock_is_not_stale_at_eleven_seconds() {
        let (tmp, env) = sandbox();
        let dir = tmp.path().join("x.lock");
        std::fs::create_dir(&dir).unwrap();
        backdate(&dir, Duration::from_secs(11));
        assert!(
            proper_lockfile(
                &env,
                &dir,
                Duration::from_millis(200),
                CREDENTIALS_STALENESS
            )
            .is_err()
        );
    }

    #[test]
    fn a_takeover_in_progress_declines_and_a_dead_one_is_cleared() {
        let (tmp, _env) = sandbox();
        let dir = tmp.path().join("x.lock");
        std::fs::create_dir(&dir).unwrap();
        backdate(&dir, Duration::from_secs(30));
        let takeover = with_suffix(&dir, TAKEOVER_SUFFIX);
        std::fs::create_dir(&takeover).unwrap();
        assert!(!remove_if_still_stale(&dir, CONFIG_STALENESS));
        assert!(takeover.exists(), "a live takeover is left alone");
        backdate(&takeover, Duration::from_secs(6));
        assert!(!remove_if_still_stale(&dir, CONFIG_STALENESS));
        assert!(!takeover.exists(), "a dead takeover is cleared");
        assert!(remove_if_still_stale(&dir, CONFIG_STALENESS));
        assert!(!dir.exists());
    }

    #[test]
    fn the_credential_pair_is_taken_and_released() {
        let (_t, env) = sandbox();
        let lock = claude_credentials_lock(&env, Duration::from_secs(1)).unwrap();
        assert!(oauth_refresh_lock_dir(&env).is_dir());
        assert!(credentials_lock_dir(&env).is_dir());
        drop(lock);
        assert!(!oauth_refresh_lock_dir(&env).exists());
        assert!(!credentials_lock_dir(&env).exists());
    }

    #[test]
    fn touching_advances_the_mtime() {
        let (tmp, _env) = sandbox();
        let dir = tmp.path().join("d");
        std::fs::create_dir(&dir).unwrap();
        backdate(&dir, Duration::from_secs(100));
        touch_dir(&dir).unwrap();
        assert!(age(&dir, true).unwrap() < Duration::from_secs(5));
    }
}
