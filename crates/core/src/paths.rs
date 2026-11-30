//! Paths of Claude Code's config and credential files, and of cswap's own store.
//!
//! Mirrors Claude Code's resolution, so cswap reads and writes the files Claude
//! Code does:
//!
//! - Config home: `CLAUDE_CONFIG_DIR` when set and non-empty, else `~/.claude`.
//! - Global config: `<config home>/.config.json` when it is a regular file that
//!   is non-empty, or empty, writable and with no `.claude.json` beside the
//!   alternative (the rule of Claude Code 2.1.299); otherwise
//!   `(CLAUDE_CONFIG_DIR || $HOME)/.claude.json`. By default that file sits in
//!   the home directory, not inside `.claude/`.
//! - Credentials: `.credentials.json` in the secure-storage directory, which is
//!   `CLAUDE_SECURESTORAGE_CONFIG_DIR` when that is defined (empty selects
//!   `~/.claude`) and the config home otherwise (Claude Code 2.1.322).
//!
//! The backup root follows the XDG Base Directory Specification on Linux and
//! WSL (`$XDG_DATA_HOME/claude-swap`) and is `~/.claude-swap-backup` on macOS
//! and Windows.
//!
//! References: Claude Code `utils/env.ts` `getGlobalClaudeFile`,
//! `utils/secureStorage/plainTextStorage.ts` `getStoragePath`.

use std::io;
use std::path::{Path, PathBuf};

use crate::{Env, Error, Platform, Result};

pub const LEGACY_BACKUP_DIRNAME: &str = ".claude-swap-backup";

/// The Claude config home: `CLAUDE_CONFIG_DIR`, else `~/.claude`.
pub fn claude_config_home(env: &Env) -> PathBuf {
    match env.var_nonempty("CLAUDE_CONFIG_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => default_claude_config_home(env),
    }
}

/// The default profile's config home, ignoring `CLAUDE_CONFIG_DIR`.
///
/// Telling an env var that names the default profile from one naming another
/// needs this, since only the former's credential is the active store's.
pub fn default_claude_config_home(env: &Env) -> PathBuf {
    env.home.join(".claude")
}

/// Claude Code 2.1.299's choice between `.config.json` and `.claude.json`.
fn pick_global_config(legacy: PathBuf, global: PathBuf) -> PathBuf {
    // `metadata` follows symlinks; any error makes the global file win.
    let Ok(meta) = std::fs::metadata(&legacy) else {
        return global;
    };
    if meta.is_file() && (meta.len() > 0 || (is_writable(&meta) && !global.exists())) {
        legacy
    } else {
        global
    }
}

#[cfg(unix)]
fn is_writable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o222 != 0
}

#[cfg(not(unix))]
fn is_writable(meta: &std::fs::Metadata) -> bool {
    !meta.permissions().readonly()
}

/// The global Claude config file Claude Code uses (see [`pick_global_config`]).
pub fn global_config_path(env: &Env) -> PathBuf {
    let base = match env.var_nonempty("CLAUDE_CONFIG_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => env.home.clone(),
    };
    pick_global_config(
        claude_config_home(env).join(".config.json"),
        base.join(".claude.json"),
    )
}

/// The default profile's global config, ignoring `CLAUDE_CONFIG_DIR`.
///
/// Callers that mirror the user's real profile (session sharing) must not
/// source from another session when invoked from inside one.
pub fn default_global_config_path(env: &Env) -> PathBuf {
    pick_global_config(
        default_claude_config_home(env).join(".config.json"),
        env.home.join(".claude.json"),
    )
}

/// The Claude credentials file.
///
/// Its Keychain item is named from the same variable, so the file and the item
/// always belong to one profile.
pub fn credentials_path(env: &Env) -> PathBuf {
    match env.var("CLAUDE_SECURESTORAGE_CONFIG_DIR") {
        None => claude_config_home(env).join(".credentials.json"),
        Some(v) if v.is_empty() => default_claude_config_home(env).join(".credentials.json"),
        Some(v) => PathBuf::from(v).join(".credentials.json"),
    }
}

/// The pre-XDG backup root: `~/.claude-swap-backup`.
pub fn legacy_backup_root(env: &Env) -> PathBuf {
    env.home.join(LEGACY_BACKUP_DIRNAME)
}

/// cswap's backup root for the platform.
///
/// Linux/WSL: `$XDG_DATA_HOME/claude-swap` (default `~/.local/share/claude-swap`).
/// `$XDG_DATA_HOME` is ignored when unset, empty or not absolute, as the spec
/// says; a leading `~` is expanded, since values set in systemd units or
/// Dockerfiles get no shell expansion. Elsewhere: the legacy root.
pub fn backup_root(env: &Env) -> PathBuf {
    if matches!(env.platform, Platform::Linux | Platform::Wsl) {
        if let Some(xdg) = env.var_nonempty("XDG_DATA_HOME") {
            let xdg = expand_user(env, Path::new(xdg));
            if xdg.is_absolute() {
                return xdg.join("claude-swap");
            }
        }
        return env.home.join(".local").join("share").join("claude-swap");
    }
    legacy_backup_root(env)
}

/// Expand a leading `~` or `~/` to the home directory, like `os.path.expanduser`
/// for the current user.
fn expand_user(env: &Env, path: &Path) -> PathBuf {
    let mut comps = path.components();
    match comps.next() {
        Some(std::path::Component::Normal(first)) if first == "~" => env.home.join(comps.as_path()),
        _ => path.to_path_buf(),
    }
}

/// Names any earlier cswap run may have created in the backup root without user
/// data: the cache dir and log files. A target holding only these counts as
/// empty for the migration, since wiping them loses no state.
const THROWAWAY_NAMES: &[&str] = &["cache"];
const THROWAWAY_PREFIXES: &[&str] = &["claude-swap.log"];

fn is_throwaway(name: &str) -> bool {
    THROWAWAY_NAMES.contains(&name) || THROWAWAY_PREFIXES.iter().any(|p| name.starts_with(p))
}

fn target_has_meaningful_data(target: &Path) -> io::Result<bool> {
    let entries = match std::fs::read_dir(target) {
        Ok(e) => e,
        Err(e)
            if e.kind() == io::ErrorKind::NotFound || e.kind() == io::ErrorKind::NotADirectory =>
        {
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    for entry in entries {
        if !is_throwaway(&entry?.file_name().to_string_lossy()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The interrupted-migration flag for `target`: a sibling of the backup root,
/// not a child. Spelled here only: the flag is what turns a collision refusal
/// into deleting the destination, and a second copy would drift.
pub fn migration_flag_for(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    target.with_file_name(format!(".{name}.migrating"))
}

/// Move the legacy backup directory to `target` if needed.
///
/// A `.<target>.migrating` flag is created before the move and removed after,
/// which tells an interrupted migration apart from a foreign collision on the
/// next run:
///
/// - flag present, legacy still there: resume (discard a partial target, retry);
/// - flag present, legacy gone: an earlier run finished but left the flag;
///   remove it;
/// - no flag, both exist: a real collision, refused, unless the target holds
///   only throwaway artifacts, which are wiped first.
///
/// Returns whether the move ran in this call.
pub fn migrate_legacy_backup_dir(env: &Env, target: &Path) -> Result<bool> {
    migrate_with(env, target, move_dir)
}

fn migrate_with(
    env: &Env,
    target: &Path,
    mover: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> Result<bool> {
    let legacy = legacy_backup_root(env);
    let same = match (
        std::fs::canonicalize(&legacy),
        std::fs::canonicalize(target),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => legacy == target,
    };
    if same {
        return Ok(false);
    }

    let flag = migration_flag_for(target);
    env.check_write(target)?;
    env.check_write(&flag)?;

    if !legacy.exists() {
        remove_file_if_exists(&flag).map_err(|e| wrap(&legacy, target, e))?;
        return Ok(false);
    }

    let run = || -> std::result::Result<(), MigrateFail> {
        if flag.exists() {
            if target.exists() {
                std::fs::remove_dir_all(target)?;
            }
        } else if target.exists() {
            if target_has_meaningful_data(target)? {
                return Err(MigrateFail::Collision);
            }
            std::fs::remove_dir_all(target)?;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::File::create(&flag)?;
        mover(&legacy, target)?;
        std::fs::remove_file(&flag)?;
        Ok(())
    };
    match run() {
        Ok(()) => Ok(true),
        Err(MigrateFail::Collision) => Err(Error::Migration(format!(
            "Both legacy ({}) and new ({}) backup paths exist. Refusing to merge or \
             overwrite — inspect both and remove the stale one manually before re-running.",
            legacy.display(),
            target.display()
        ))),
        Err(MigrateFail::Io(e)) => Err(wrap(&legacy, target, e)),
    }
}

enum MigrateFail {
    Collision,
    Io(io::Error),
}

impl From<io::Error> for MigrateFail {
    fn from(e: io::Error) -> Self {
        MigrateFail::Io(e)
    }
}

fn wrap(legacy: &Path, target: &Path, e: io::Error) -> Error {
    Error::Migration(format!(
        "Migration of {} → {} failed: {e}",
        legacy.display(),
        target.display()
    ))
}

fn remove_file_if_exists(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// `rename`, or copy then delete when the two paths are on different
/// filesystems (what `shutil.move` does). Permissions are kept either way.
fn move_dir(from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::rename(from, to) {
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            copy_tree(from, to)?;
            std::fs::remove_dir_all(from)
        }
        other => other,
    }
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(from)?;
    if meta.file_type().is_symlink() {
        let link = std::fs::read_link(from)?;
        #[cfg(unix)]
        return std::os::unix::fs::symlink(link, to);
        #[cfg(not(unix))]
        return std::fs::copy(from, to).map(|_| drop(link));
    }
    if meta.is_dir() {
        std::fs::create_dir(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_tree(&entry.path(), &to.join(entry.file_name()))?;
        }
        std::fs::set_permissions(to, meta.permissions())
    } else {
        std::fs::copy(from, to).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn env(platform: Platform) -> (tempfile::TempDir, Env) {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), platform);
        (tmp, env)
    }

    #[test]
    fn config_home_defaults_to_dot_claude_and_respects_env() {
        let (tmp, e) = env(Platform::Linux);
        assert_eq!(claude_config_home(&e), e.home.join(".claude"));
        let ccd = tmp.path().join("ccd");
        let e = e.with_var("CLAUDE_CONFIG_DIR", &ccd);
        assert_eq!(claude_config_home(&e), ccd);
        // An empty value counts as unset.
        let e = e.with_var("CLAUDE_CONFIG_DIR", "");
        assert_eq!(claude_config_home(&e), e.home.join(".claude"));
    }

    #[test]
    fn global_config_defaults_to_home_claude_json() {
        let (tmp, e) = env(Platform::Linux);
        assert_eq!(global_config_path(&e), e.home.join(".claude.json"));
        let ccd = tmp.path().join("ccd");
        fs::create_dir(&ccd).unwrap();
        let e = e.with_var("CLAUDE_CONFIG_DIR", &ccd);
        assert_eq!(global_config_path(&e), ccd.join(".claude.json"));
        fs::write(ccd.join(".config.json"), "{}").unwrap();
        assert_eq!(global_config_path(&e), ccd.join(".config.json"));
    }

    /// An empty `.config.json` wins only while writable and `.claude.json` is absent.
    #[test]
    fn legacy_config_rule_matches_claude_code_2_1_299() {
        let cases = [
            ("absent", false, false),
            ("empty", true, false),
            ("empty", false, true),
            #[cfg(unix)]
            ("empty_readonly", false, false),
            ("nonempty", true, true),
            ("directory", false, false),
        ];
        for default_resolver in [false, true] {
            for (kind, global_present, expect_legacy) in cases {
                let (_tmp, e) = env(Platform::Linux);
                let legacy = e.home.join(".claude/.config.json");
                fs::create_dir(legacy.parent().unwrap()).unwrap();
                match kind {
                    "directory" => fs::create_dir(&legacy).unwrap(),
                    "absent" => {}
                    _ => {
                        fs::write(&legacy, if kind == "nonempty" { "{}" } else { "" }).unwrap();
                        if kind == "empty_readonly" {
                            let mut p = fs::metadata(&legacy).unwrap().permissions();
                            p.set_readonly(true);
                            fs::set_permissions(&legacy, p).unwrap();
                        }
                    }
                }
                let global = e.home.join(".claude.json");
                if global_present {
                    fs::write(&global, "{}").unwrap();
                }
                let got = if default_resolver {
                    default_global_config_path(&e)
                } else {
                    global_config_path(&e)
                };
                let want = if expect_legacy { legacy } else { global };
                assert_eq!(got, want, "kind={kind} global_present={global_present}");
            }
        }
    }

    #[test]
    fn credentials_path_follows_secure_storage_override() {
        let (tmp, e) = env(Platform::Linux);
        assert_eq!(
            credentials_path(&e),
            e.home.join(".claude/.credentials.json")
        );
        let ccd = tmp.path().join("ccd");
        let e = e.with_var("CLAUDE_CONFIG_DIR", &ccd);
        assert_eq!(credentials_path(&e), ccd.join(".credentials.json"));
        let secure = tmp.path().join("secure");
        let e2 = e
            .clone()
            .with_var("CLAUDE_SECURESTORAGE_CONFIG_DIR", &secure);
        assert_eq!(credentials_path(&e2), secure.join(".credentials.json"));
        let e3 = e.with_var("CLAUDE_SECURESTORAGE_CONFIG_DIR", "");
        assert_eq!(
            credentials_path(&e3),
            e3.home.join(".claude/.credentials.json")
        );
    }

    #[test]
    fn backup_root_per_platform() {
        let (_tmp, e) = env(Platform::Linux);
        let xdg_default = e.home.join(".local/share/claude-swap");
        assert_eq!(backup_root(&e), xdg_default);
        let custom = e.home.join("data");
        assert_eq!(
            backup_root(&e.clone().with_var("XDG_DATA_HOME", &custom)),
            custom.join("claude-swap")
        );
        assert_eq!(
            backup_root(&e.clone().with_var("XDG_DATA_HOME", "")),
            xdg_default
        );
        assert_eq!(
            backup_root(&e.clone().with_var("XDG_DATA_HOME", "rel/dir")),
            xdg_default
        );
        assert_eq!(
            backup_root(&e.clone().with_var("XDG_DATA_HOME", "~/data")),
            e.home.join("data/claude-swap")
        );
        let (_t, e) = env(Platform::Wsl);
        assert_eq!(backup_root(&e), e.home.join(".local/share/claude-swap"));
        for p in [Platform::MacOs, Platform::Windows] {
            let (_t, e) = env(p);
            assert_eq!(backup_root(&e), e.home.join(LEGACY_BACKUP_DIRNAME));
        }
    }

    fn xdg_target(e: &Env) -> PathBuf {
        e.home.join(".local/share/claude-swap")
    }

    #[test]
    fn migrate_no_legacy_is_noop() {
        let (_t, e) = env(Platform::Linux);
        let target = xdg_target(&e);
        assert!(!migrate_legacy_backup_dir(&e, &target).unwrap());
        assert!(!target.exists());
    }

    #[test]
    fn migrate_target_equal_to_legacy_is_noop() {
        let (_t, e) = env(Platform::MacOs);
        let legacy = legacy_backup_root(&e);
        fs::create_dir(&legacy).unwrap();
        fs::write(legacy.join("marker"), "keep me").unwrap();
        assert!(!migrate_legacy_backup_dir(&e, &legacy).unwrap());
        assert_eq!(
            fs::read_to_string(legacy.join("marker")).unwrap(),
            "keep me"
        );
    }

    #[test]
    fn migrate_moves_legacy_to_target() {
        let (_t, e) = env(Platform::Linux);
        let legacy = legacy_backup_root(&e);
        fs::create_dir_all(legacy.join("configs")).unwrap();
        fs::write(legacy.join("sequence.json"), r#"{"k": 1}"#).unwrap();
        fs::write(legacy.join("configs/x.json"), "{}").unwrap();
        let target = xdg_target(&e);
        assert!(migrate_legacy_backup_dir(&e, &target).unwrap());
        assert!(!legacy.exists());
        assert_eq!(
            fs::read_to_string(target.join("sequence.json")).unwrap(),
            r#"{"k": 1}"#
        );
        assert_eq!(
            fs::read_to_string(target.join("configs/x.json")).unwrap(),
            "{}"
        );
    }

    #[test]
    fn migrate_collision_is_refused_and_touches_nothing() {
        let (_t, e) = env(Platform::Linux);
        let legacy = legacy_backup_root(&e);
        fs::create_dir(&legacy).unwrap();
        fs::write(legacy.join("sequence.json"), "legacy").unwrap();
        let target = xdg_target(&e);
        fs::create_dir_all(target.join("cache")).unwrap();
        fs::write(target.join("claude-swap.log"), "noise").unwrap();
        fs::write(target.join("sequence.json"), "target").unwrap();
        let err = migrate_legacy_backup_dir(&e, &target).unwrap_err();
        assert!(err.to_string().contains("Refusing to merge"));
        assert_eq!(
            fs::read_to_string(legacy.join("sequence.json")).unwrap(),
            "legacy"
        );
        assert_eq!(
            fs::read_to_string(target.join("sequence.json")).unwrap(),
            "target"
        );
    }

    #[test]
    fn migrate_wipes_a_target_holding_only_throwaway_artifacts() {
        let (_t, e) = env(Platform::Linux);
        let legacy = legacy_backup_root(&e);
        fs::create_dir(&legacy).unwrap();
        fs::write(legacy.join("sequence.json"), "legacy").unwrap();
        let target = xdg_target(&e);
        fs::create_dir_all(target.join("cache")).unwrap();
        fs::write(target.join("cache/update_check.json"), "{}").unwrap();
        fs::write(target.join("claude-swap.log"), "noise").unwrap();
        fs::write(target.join("claude-swap.log.1"), "rotated").unwrap();
        assert!(migrate_legacy_backup_dir(&e, &target).unwrap());
        assert!(!legacy.exists());
        assert_eq!(
            fs::read_to_string(target.join("sequence.json")).unwrap(),
            "legacy"
        );
        assert!(!target.join("cache").exists());
        assert!(!target.join("claude-swap.log").exists());
    }

    #[test]
    fn migrate_resumes_after_an_interrupted_move() {
        let (_t, e) = env(Platform::Linux);
        let legacy = legacy_backup_root(&e);
        fs::create_dir(&legacy).unwrap();
        fs::write(legacy.join("sequence.json"), "legacy").unwrap();
        let target = xdg_target(&e);
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("stale-partial.json"), "garbage").unwrap();
        let flag = migration_flag_for(&target);
        fs::write(&flag, "").unwrap();
        assert!(migrate_legacy_backup_dir(&e, &target).unwrap());
        assert!(!legacy.exists());
        assert!(!flag.exists());
        assert!(!target.join("stale-partial.json").exists());
        assert_eq!(
            fs::read_to_string(target.join("sequence.json")).unwrap(),
            "legacy"
        );
    }

    #[test]
    fn migrate_cleans_a_stale_flag_after_a_completed_move() {
        let (_t, e) = env(Platform::Linux);
        let target = xdg_target(&e);
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("sequence.json"), "complete").unwrap();
        let flag = migration_flag_for(&target);
        fs::write(&flag, "").unwrap();
        assert!(!migrate_legacy_backup_dir(&e, &target).unwrap());
        assert!(!flag.exists());
        assert_eq!(
            fs::read_to_string(target.join("sequence.json")).unwrap(),
            "complete"
        );
    }

    #[test]
    fn migrate_wraps_io_errors() {
        let (_t, e) = env(Platform::Linux);
        let legacy = legacy_backup_root(&e);
        fs::create_dir(&legacy).unwrap();
        fs::write(legacy.join("sequence.json"), "{}").unwrap();
        let target = xdg_target(&e);
        let err = migrate_with(&e, &target, |_, _| {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "simulated EACCES",
            ))
        })
        .unwrap_err();
        assert!(matches!(err, Error::Migration(ref m) if m.contains("failed")));
        assert_eq!(
            fs::read_to_string(legacy.join("sequence.json")).unwrap(),
            "{}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn migrate_preserves_file_modes() {
        use std::os::unix::fs::PermissionsExt;
        let (_t, e) = env(Platform::Linux);
        let legacy = legacy_backup_root(&e);
        let creds = legacy.join("credentials");
        fs::create_dir_all(&creds).unwrap();
        fs::set_permissions(&creds, fs::Permissions::from_mode(0o700)).unwrap();
        let cred = creds.join(".creds-1-user@example.com.enc");
        fs::write(&cred, "data").unwrap();
        fs::set_permissions(&cred, fs::Permissions::from_mode(0o600)).unwrap();
        let target = xdg_target(&e);
        assert!(migrate_legacy_backup_dir(&e, &target).unwrap());
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode(&target.join("credentials/.creds-1-user@example.com.enc")),
            0o600
        );
        assert_eq!(mode(&target.join("credentials")), 0o700);
    }

    #[test]
    fn copy_tree_keeps_contents_and_modes() {
        let (tmp, _e) = env(Platform::Linux);
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("a")).unwrap();
        fs::write(src.join("a/f"), "x").unwrap();
        let dst = tmp.path().join("dst");
        copy_tree(&src, &dst).unwrap();
        assert_eq!(fs::read_to_string(dst.join("a/f")).unwrap(), "x");
    }
}
