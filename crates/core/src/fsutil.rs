//! Filesystem primitives: atomic publish, Windows-tolerant replace and read,
//! and links (symlinks, and junctions on Windows). Ports `fsutil.py`.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use crate::{Env, Result};

/// Windows error codes that usually mean someone else has the file open right
/// now: ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION.
/// Antivirus and the indexer open freshly written files opportunistically; a
/// replace onto one failed at ~44% of attempts in a scanned temp directory.
/// ACCESS_DENIED can also be persistent (ACLs), which surfaces once the bounded
/// retries run out, after about 0.75 s.
const TRANSIENT_WIN_ERRORS: [i32; 3] = [5, 32, 33];
const RETRY_ATTEMPTS: u32 = 10;
const RETRY_INITIAL: Duration = Duration::from_millis(2);
const RETRY_CAP: Duration = Duration::from_millis(250);

fn is_transient(e: &io::Error) -> bool {
    cfg!(windows)
        && e.raw_os_error()
            .is_some_and(|c| TRANSIENT_WIN_ERRORS.contains(&c))
}

/// Run `op`, retrying while `transient` says the failure is contention, with a
/// doubling delay capped at 250 ms.
fn retry<T>(
    attempts: u32,
    transient: impl Fn(&io::Error) -> bool,
    mut op: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    assert!(attempts >= 1, "attempts must be >= 1");
    let mut delay = RETRY_INITIAL;
    for attempt in 0..attempts {
        match op() {
            Ok(v) => return Ok(v),
            Err(e) if !transient(&e) || attempt == attempts - 1 => return Err(e),
            Err(_) => {
                std::thread::sleep(delay);
                delay = (delay * 2).min(RETRY_CAP);
            }
        }
    }
    unreachable!()
}

/// `rename` over `dst`, retried past transient Windows sharing failures. POSIX
/// rename never fails this way, so it is never retried there.
pub fn replace_with_retry(src: &Path, dst: &Path) -> io::Result<()> {
    retry(RETRY_ATTEMPTS, is_transient, || std::fs::rename(src, dst))
}

/// Read UTF-8 text, retried past the same transient Windows failures.
///
/// The roster is published by renaming onto `sequence.json`, so it is freshly
/// modified exactly when antivirus opens it, and a reader in that window gets a
/// sharing violation. On POSIX an access error is real and surfaces at once.
pub fn read_text_with_retry(path: &Path) -> io::Result<String> {
    retry(RETRY_ATTEMPTS, is_transient, || {
        std::fs::read_to_string(path)
    })
}

/// Linux's SYMLOOP_MAX; deeper chains are refused as loops.
const MAX_LINK_HOPS: usize = 40;

/// Where a publish to `path` lands: `path` itself or, for a symlink, the end of
/// its chain.
///
/// Written through a link rather than over it: a rename replaces the directory
/// entry, so renaming onto a symlink detaches it and the link's target silently
/// stops receiving updates. Claude Code's config writer writes through a
/// symlinked `~/.claude.json` for the same reason. The whole chain is resolved,
/// a missing final referent is allowed (a dangling link writes where it
/// points), and a loop is an error.
pub fn publish_target(path: &Path) -> io::Result<PathBuf> {
    if !is_symlink(path) {
        return Ok(path.to_path_buf());
    }
    let mut current = path.to_path_buf();
    for _ in 0..MAX_LINK_HOPS {
        if !is_symlink(&current) {
            return resolve_existing_prefix(&current);
        }
        let stored = std::fs::read_link(&current)?;
        current = match current.parent() {
            Some(parent) if stored.is_relative() => parent.join(stored),
            _ => stored,
        };
    }
    Err(io::Error::other(format!(
        "too many levels of symbolic links: {}",
        path.display()
    )))
}

/// Canonicalise the parent of a link chain's end, so `..` in a stored target
/// is resolved by the filesystem rather than lexically. Refuses a missing parent.
fn resolve_existing_prefix(p: &Path) -> io::Result<PathBuf> {
    match std::fs::canonicalize(p) {
        Ok(c) => Ok(c),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let (Some(parent), Some(name)) = (p.parent(), p.file_name()) else {
                return Err(e);
            };
            Ok(std::fs::canonicalize(parent)?.join(name))
        }
        Err(e) => Err(e),
    }
}

fn is_symlink(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())
}

/// A filesystem without fsync answers one of these; the write goes ahead
/// without that durability (Claude Code's writer tolerates the same set:
/// EINVAL, ENOTSUP, EOPNOTSUPP, ENOSYS). Anything else, EIO above all, fails.
fn fsync_unsupported(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
    )
}

/// The temp file prefix keeps at most this many characters of the target name,
/// so a target near NAME_MAX still gets a temp that fits.
const TEMP_PREFIX_CHARS: usize = 40;

#[derive(Debug, Clone, Copy)]
pub struct WriteOptions {
    /// Unix mode of the published file. Ignored on Windows.
    pub mode: u32,
    /// Publish onto the end of a symlink chain (the default). `false` for a
    /// path the user typed, where a planted link must not redirect the write:
    /// the rename then replaces the link itself.
    pub follow_symlinks: bool,
}

impl Default for WriteOptions {
    fn default() -> Self {
        WriteOptions {
            mode: 0o600,
            follow_symlinks: true,
        }
    }
}

/// Publish `data` at `path` by temp file and rename.
///
/// The temp is created beside the target (0600 from creation, same filesystem),
/// written, given `mode`, fsynced and renamed over the target. A reader sees
/// the old file or the new one, never a partial one: Claude Code watches
/// `~/.claude.json` and treats a torn read as a corrupted config.
///
/// A failure before the rename leaves the destination as it was and removes
/// the temp. Parents are not created, and there is no in-place fallback when
/// the rename is refused (a bind-mounted target answers EBUSY and the write fails).
pub fn atomic_write_bytes(env: &Env, path: &Path, data: &[u8], opts: WriteOptions) -> Result<()> {
    let target = if opts.follow_symlinks {
        publish_target(path)?
    } else {
        path.to_path_buf()
    };
    env.check_write(&target)?;
    let dir = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    let prefix: String = name.chars().take(TEMP_PREFIX_CHARS).collect();
    let tmp = tempfile::Builder::new()
        .prefix(&format!("{prefix}."))
        .suffix(".tmp")
        .tempfile_in(dir)?;
    let (mut file, tmp_path) = tmp.into_parts();
    file.write_all(data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(opts.mode))?;
    }
    if let Err(e) = file.sync_all()
        && !fsync_unsupported(&e)
    {
        return Err(e.into());
    }
    drop(file);
    // On error `tmp_path` is dropped, which deletes the temp.
    replace_with_retry(&tmp_path, &target)?;
    // Published: the temp name no longer exists, so nothing is left to delete.
    let _ = tmp_path.keep();
    Ok(())
}

/// [`atomic_write_bytes`] for UTF-8 text.
pub fn atomic_write_text(env: &Env, path: &Path, text: &str, opts: WriteOptions) -> Result<()> {
    atomic_write_bytes(env, path, text.as_bytes(), opts)
}

// Links. A link here is a directory entry that leads elsewhere and holds no data:
// a symlink anywhere, or a junction on Windows. Junctions matter because they
// are the one directory link an ordinary Windows user can make, and the
// standard library does not count them as symlinks. Code that must tell a
// cswap-made link from user data uses `is_link`.

/// Whether `path` is a symlink or a Windows junction, dangling or not.
pub fn is_link(path: &Path) -> bool {
    #[cfg(windows)]
    if junction::exists(path).unwrap_or(false) {
        return true;
    }
    is_symlink(path)
}

const EXTENDED_PREFIX: &str = r"\\?\";
const EXTENDED_UNC_PREFIX: &str = r"\\?\UNC\";

/// Drop the extended-length prefix Windows puts on a stored link target.
fn without_extended_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(EXTENDED_UNC_PREFIX) {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(EXTENDED_PREFIX) {
        rest.to_owned()
    } else {
        path.to_owned()
    }
}

fn stored_link_target(link: &Path) -> io::Result<PathBuf> {
    #[cfg(windows)]
    if junction::exists(link).unwrap_or(false) {
        return junction::get_target(link);
    }
    std::fs::read_link(link)
}

/// Whether the link at `link` stores `target` as its destination.
///
/// Compares the stored path, not where it leads: a link to an intermediate
/// symlink differs from one to the resolved file. False for a non-link.
pub fn link_points_at(link: &Path, target: &Path) -> bool {
    stored_link_target(link)
        .is_ok_and(|s| PathBuf::from(without_extended_prefix(&s.to_string_lossy())) == target)
}

/// Remove a symlink or junction itself, never what it leads to.
pub fn remove_link(link: &Path) -> io::Result<()> {
    std::fs::remove_file(link).or_else(|_| std::fs::remove_dir(link))
}

/// Put a directory link at `link` leading to `target`: a symlink on POSIX, a
/// junction on Windows (needs no privilege, stores an absolute path, and Claude
/// Code reads through it as through a symlink). A filesystem without reparse
/// points refuses; [`can_junction`] says so in advance.
pub fn make_dir_link(target: &Path, link: &Path) -> io::Result<()> {
    #[cfg(windows)]
    return junction::create(target, link);
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, link);
}

/// Put a symlink at `link` leading to the file `target`. On Windows this needs
/// Developer Mode or an elevated token; [`can_symlink`] says so in advance.
pub fn make_file_link(target: &Path, link: &Path) -> io::Result<()> {
    #[cfg(windows)]
    return std::os::windows::fs::symlink_file(target, link);
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, link);
}

/// `(directory, kind)` -> answer: each probe runs once per process.
static LINK_PROBES: Mutex<Option<HashMap<(PathBuf, String), bool>>> = Mutex::new(None);

#[cfg_attr(not(windows), allow(dead_code))]
fn probe_link(directory: &Path, kind: &str, make: impl FnOnce(&Path) -> io::Result<()>) -> bool {
    let abs = std::path::absolute(directory).unwrap_or_else(|_| directory.to_path_buf());
    let key = (abs, kind.to_owned());
    let mut guard = LINK_PROBES.lock().unwrap();
    let probes = guard.get_or_insert_with(HashMap::new);
    if let Some(&answer) = probes.get(&key) {
        return answer;
    }
    let probe = directory.join(format!(".cswap-link-probe-{}", std::process::id()));
    let _ = remove_link(&probe); // left by an interrupted probe
    let answer = make(&probe).is_ok();
    let _ = remove_link(&probe);
    probes.insert(key, answer);
    answer
}

/// Whether this process may create a file symlink in `directory`. Always true
/// off Windows; on Windows one dangling probe link is made and removed, once
/// per directory per process.
pub fn can_symlink(directory: &Path) -> bool {
    if !cfg!(windows) {
        return true;
    }
    probe_link(directory, "symlink", |probe| {
        make_file_link(Path::new("cswap-link-probe"), probe)
    })
}

/// Whether a directory link from `directory` to `target` (`directory` itself
/// when `None`) can be made. Always true off Windows; on Windows a junction
/// needs NTFS or ReFS, so one is made and removed, once per directory and
/// target per process.
pub fn can_junction(directory: &Path, target: Option<&Path>) -> bool {
    if !cfg!(windows) {
        return true;
    }
    let to = std::path::absolute(target.unwrap_or(directory))
        .unwrap_or_else(|_| directory.to_path_buf());
    let kind = format!("junction:{}", to.display()).to_lowercase();
    probe_link(directory, &kind, |probe| make_dir_link(&to, probe))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Platform;
    use std::cell::Cell;
    use std::fs;

    fn sandbox() -> (tempfile::TempDir, Env) {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        (tmp, env)
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut v: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn retry_retries_transient_errors_then_succeeds() {
        let calls = Cell::new(0);
        let r = retry(
            10,
            |_| true,
            || {
                calls.set(calls.get() + 1);
                if calls.get() < 3 {
                    Err(io::Error::other("busy"))
                } else {
                    Ok(7)
                }
            },
        );
        assert_eq!(r.unwrap(), 7);
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn retry_gives_up_after_attempts() {
        let calls = Cell::new(0);
        let r: io::Result<()> = retry(
            3,
            |_| true,
            || {
                calls.set(calls.get() + 1);
                Err(io::Error::other("busy"))
            },
        );
        assert!(r.is_err());
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn retry_does_not_retry_real_errors() {
        let calls = Cell::new(0);
        let r: io::Result<()> = retry(
            10,
            |_| false,
            || {
                calls.set(calls.get() + 1);
                Err(io::Error::other("real"))
            },
        );
        assert!(r.is_err());
        assert_eq!(calls.get(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn posix_never_treats_an_error_as_transient() {
        assert!(!is_transient(&io::Error::from_raw_os_error(5)));
        assert!(!is_transient(&io::Error::from_raw_os_error(32)));
    }

    #[test]
    fn atomic_write_publishes_and_leaves_no_temp() {
        let (tmp, env) = sandbox();
        let target = tmp.path().join("cfg.json");
        fs::write(&target, "old").unwrap();
        atomic_write_text(&env, &target, "new", WriteOptions::default()).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        assert_eq!(entries(tmp.path()), ["cfg.json", "home"]);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_sets_the_mode() {
        use std::os::unix::fs::PermissionsExt;
        let (tmp, env) = sandbox();
        let target = tmp.path().join("cred");
        atomic_write_text(&env, &target, "x", WriteOptions::default()).unwrap();
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let opts = WriteOptions {
            mode: 0o644,
            ..Default::default()
        };
        atomic_write_text(&env, &target, "y", opts).unwrap();
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    #[test]
    fn failed_publish_leaves_destination_untouched_and_no_temp() {
        let (tmp, env) = sandbox();
        // The target is a non-empty directory, so the rename is refused.
        let target = tmp.path().join("dir");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep"), "k").unwrap();
        assert!(atomic_write_text(&env, &target, "new", WriteOptions::default()).is_err());
        assert_eq!(fs::read_to_string(target.join("keep")).unwrap(), "k");
        assert_eq!(entries(tmp.path()), ["dir", "home"]);
    }

    #[test]
    fn missing_parent_is_not_created() {
        let (tmp, env) = sandbox();
        let target = tmp.path().join("nope/cfg.json");
        assert!(atomic_write_text(&env, &target, "x", WriteOptions::default()).is_err());
        assert!(!tmp.path().join("nope").exists());
    }

    #[test]
    fn bytes_round_trip() {
        let (tmp, env) = sandbox();
        let target = tmp.path().join("b");
        let data: Vec<u8> = (0..=255).collect();
        atomic_write_bytes(&env, &target, &data, WriteOptions::default()).unwrap();
        assert_eq!(fs::read(&target).unwrap(), data);
    }

    #[test]
    fn sandbox_refuses_a_write_outside_it() {
        let (_tmp, env) = sandbox();
        let other = tempfile::tempdir().unwrap();
        let target = other.path().join("x");
        assert!(atomic_write_text(&env, &target, "x", WriteOptions::default()).is_err());
        assert!(!target.exists());
    }

    #[test]
    fn a_destination_name_near_name_max_still_publishes() {
        let (tmp, env) = sandbox();
        let target = tmp.path().join("a".repeat(250));
        atomic_write_text(&env, &target, "x", WriteOptions::default()).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "x");
    }

    #[cfg(unix)]
    mod symlinks {
        use super::*;
        use std::os::unix::fs::symlink;

        #[test]
        fn writes_through_a_link_and_keeps_it() {
            let (tmp, env) = sandbox();
            let real = tmp.path().join("real.json");
            fs::write(&real, "old").unwrap();
            let link = tmp.path().join("link.json");
            symlink(&real, &link).unwrap();
            atomic_write_text(&env, &link, "new", WriteOptions::default()).unwrap();
            assert!(is_symlink(&link));
            assert_eq!(fs::read_to_string(&real).unwrap(), "new");
        }

        #[test]
        fn follows_a_relative_two_hop_chain() {
            let (tmp, env) = sandbox();
            let d = tmp.path().join("d");
            fs::create_dir(&d).unwrap();
            fs::write(d.join("real"), "old").unwrap();
            symlink("d/real", tmp.path().join("hop2")).unwrap();
            symlink("hop2", tmp.path().join("hop1")).unwrap();
            atomic_write_text(
                &env,
                &tmp.path().join("hop1"),
                "new",
                WriteOptions::default(),
            )
            .unwrap();
            assert_eq!(fs::read_to_string(d.join("real")).unwrap(), "new");
            assert!(is_symlink(&tmp.path().join("hop1")));
            assert!(is_symlink(&tmp.path().join("hop2")));
        }

        #[test]
        fn dangling_link_writes_where_it_points() {
            let (tmp, env) = sandbox();
            let link = tmp.path().join("link");
            symlink("missing", &link).unwrap();
            atomic_write_text(&env, &link, "x", WriteOptions::default()).unwrap();
            assert_eq!(fs::read_to_string(tmp.path().join("missing")).unwrap(), "x");
            assert!(is_symlink(&link));
        }

        #[test]
        fn follow_symlinks_false_replaces_the_link() {
            let (tmp, env) = sandbox();
            let real = tmp.path().join("real");
            fs::write(&real, "old").unwrap();
            let link = tmp.path().join("link");
            symlink(&real, &link).unwrap();
            let opts = WriteOptions {
                follow_symlinks: false,
                ..Default::default()
            };
            atomic_write_text(&env, &link, "new", opts).unwrap();
            assert!(!is_symlink(&link));
            assert_eq!(fs::read_to_string(&real).unwrap(), "old");
            assert_eq!(fs::read_to_string(&link).unwrap(), "new");
        }

        #[test]
        fn loop_is_refused_and_writes_nothing() {
            let (tmp, env) = sandbox();
            symlink("b", tmp.path().join("a")).unwrap();
            symlink("a", tmp.path().join("b")).unwrap();
            assert!(
                atomic_write_text(&env, &tmp.path().join("a"), "x", WriteOptions::default())
                    .is_err()
            );
            assert_eq!(entries(tmp.path()), ["a", "b", "home"]);
        }

        #[test]
        fn a_link_leading_out_of_the_sandbox_is_refused() {
            let (tmp, env) = sandbox();
            let other = tempfile::tempdir().unwrap();
            let link = tmp.path().join("link");
            symlink(other.path().join("victim"), &link).unwrap();
            assert!(atomic_write_text(&env, &link, "x", WriteOptions::default()).is_err());
            assert!(!other.path().join("victim").exists());
        }

        #[test]
        fn publish_target_of_a_plain_path_is_the_path() {
            let p = Path::new("/some/plain/path.json");
            assert_eq!(publish_target(p).unwrap(), p);
        }
    }

    #[test]
    fn plain_entries_and_missing_paths_are_not_links() {
        let (tmp, _env) = sandbox();
        fs::write(tmp.path().join("f"), "").unwrap();
        assert!(!is_link(&tmp.path().join("f")));
        assert!(!is_link(&tmp.path().join("home")));
        assert!(!is_link(&tmp.path().join("missing")));
    }

    #[test]
    fn a_directory_link_is_a_link_even_when_dangling() {
        let (tmp, _env) = sandbox();
        let target = tmp.path().join("t");
        fs::create_dir(&target).unwrap();
        let link = tmp.path().join("l");
        make_dir_link(&target, &link).unwrap();
        assert!(is_link(&link));
        assert!(link_points_at(&link, &target));
        assert!(!link_points_at(&link, &tmp.path().join("other")));
        fs::remove_dir(&target).unwrap();
        assert!(is_link(&link));
    }

    #[test]
    fn not_a_link_points_nowhere() {
        let (tmp, _env) = sandbox();
        assert!(!link_points_at(
            &tmp.path().join("home"),
            &tmp.path().join("home")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn the_stored_path_counts_not_where_it_leads() {
        let (tmp, _env) = sandbox();
        let real = tmp.path().join("real");
        fs::create_dir(&real).unwrap();
        let mid = tmp.path().join("mid");
        make_dir_link(&real, &mid).unwrap();
        let link = tmp.path().join("link");
        make_dir_link(&mid, &link).unwrap();
        assert!(link_points_at(&link, &mid));
        assert!(!link_points_at(&link, &real));
    }

    #[test]
    fn extended_length_prefixes_are_stripped() {
        assert_eq!(without_extended_prefix(r"\\?\C:\Users\x"), r"C:\Users\x");
        assert_eq!(
            without_extended_prefix(r"\\?\UNC\server\share\x"),
            r"\\server\share\x"
        );
        assert_eq!(without_extended_prefix(r"C:\plain"), r"C:\plain");
    }

    #[test]
    fn remove_link_keeps_the_target() {
        let (tmp, _env) = sandbox();
        let dir = tmp.path().join("d");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("f"), "x").unwrap();
        let dlink = tmp.path().join("dl");
        make_dir_link(&dir, &dlink).unwrap();
        remove_link(&dlink).unwrap();
        assert!(!is_link(&dlink));
        assert_eq!(fs::read_to_string(dir.join("f")).unwrap(), "x");
        if can_symlink(tmp.path()) {
            let flink = tmp.path().join("fl");
            make_file_link(&dir.join("f"), &flink).unwrap();
            remove_link(&flink).unwrap();
            assert!(!is_link(&flink));
            assert!(dir.join("f").exists());
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn off_windows_both_probes_are_true_without_probing() {
        let (tmp, _env) = sandbox();
        assert!(can_symlink(tmp.path()));
        assert!(can_junction(tmp.path(), None));
        assert_eq!(entries(tmp.path()), ["home"]);
    }

    #[test]
    fn a_refused_probe_reads_as_unavailable_leaves_nothing_and_is_cached() {
        let (tmp, _env) = sandbox();
        let calls = Cell::new(0);
        for _ in 0..2 {
            let answer = probe_link(tmp.path(), "test-kind", |_| {
                calls.set(calls.get() + 1);
                Err(io::Error::other("refused"))
            });
            assert!(!answer);
        }
        assert_eq!(calls.get(), 1);
        assert_eq!(entries(tmp.path()), ["home"]);
    }
}
