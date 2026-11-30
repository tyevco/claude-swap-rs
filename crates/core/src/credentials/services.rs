//! Which macOS Keychain item holds a profile's credential.
//!
//! Ports `session.keychain_service_name` and `session._keychain_services`
//! (only these helpers of `session.py`), and `credentials.py`'s
//! `_active_oauth_keychain_services` and `_active_profile_is_default`.

use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use super::CLAUDE_CODE_KEYCHAIN_SERVICE;
use crate::Env;
use crate::paths::{claude_config_home, default_claude_config_home};

/// The Keychain service name Claude Code derives for a config dir.
///
/// Claude hashes the raw `CLAUDE_CONFIG_DIR` value, NFC-normalized and
/// unresolved (Claude Code `envUtils.ts` / `macOsKeychainHelpers.ts`): the
/// first 8 hex digits of its SHA-256. Hash exactly the string exported, never
/// a resolved or re-spelled path; a trailing slash or `./` changes the name.
pub fn keychain_service_name(config_dir: &str) -> String {
    let normalized: String = config_dir.nfc().collect();
    let digest = Sha256::digest(normalized.as_bytes());
    let hex: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{CLAUDE_CODE_KEYCHAIN_SERVICE}-{hex}")
}

/// Service names that may hold a profile's credential, in lookup order.
///
/// Claude hashes the exported `CLAUDE_CONFIG_DIR` verbatim, so a profile that
/// is a symlink was launched under one of two names: its own path, or the
/// target's, when a tool launches claude at the target directly and keeps the
/// per-account symlink as its bookkeeping (a lease). Reading only the link's
/// name would miss every rotation claude wrote under the target's. The
/// profile's own name is tried first, then the target's. A relative target is
/// joined onto the link's parent and tried in two spellings, likeliest first:
/// the lexical form with `..` collapsed (`/x/space`), offered only when it
/// names the same directory, and then the raw join (`/x/sessions/../space`,
/// what `$(dirname link)/$(readlink link)` exports). `override_service` names
/// the unsuffixed default-profile item and stands alone.
pub fn keychain_services(config_dir: &str, override_service: Option<&str>) -> Vec<String> {
    if let Some(s) = override_service {
        return vec![s.to_owned()];
    }
    let mut services = vec![keychain_service_name(config_dir)];
    let Ok(target) = std::fs::read_link(config_dir) else {
        return services;
    };
    let target = target.to_string_lossy().into_owned();
    if Path::new(&target).is_absolute() {
        services.push(keychain_service_name(&target));
        return services;
    }
    let raw = posix_join(&posix_dirname(config_dir), &target);
    let lexical = posix_normpath(&raw);
    if lexical != raw && same_file(Path::new(&lexical), Path::new(&raw)) {
        services.push(keychain_service_name(&lexical));
    }
    services.push(keychain_service_name(&raw));
    services
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// `posixpath.dirname`.
fn posix_dirname(p: &str) -> String {
    let head = match p.rfind('/') {
        Some(i) => &p[..=i],
        None => "",
    };
    if !head.is_empty() && head.chars().any(|c| c != '/') {
        head.trim_end_matches('/').to_owned()
    } else {
        head.to_owned()
    }
}

/// `posixpath.join(a, b)` for a relative `b`.
fn posix_join(a: &str, b: &str) -> String {
    if a.is_empty() || a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// `posixpath.normpath`: fold `.`, `..` and repeated slashes, lexically.
fn posix_normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let initial = if path.starts_with("//") && !path.starts_with("///") {
        2
    } else if path.starts_with('/') {
        1
    } else {
        0
    };
    let mut out: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".." || (initial == 0 && out.is_empty()) || out.last() == Some(&"..") {
            out.push(comp);
        } else if !out.is_empty() {
            out.pop();
        }
    }
    let joined = format!("{}{}", "/".repeat(initial), out.join("/"));
    if joined.is_empty() {
        ".".into()
    } else {
        joined
    }
}

/// `Path.resolve()` (non-strict): absolute, symlinks of the existing prefix
/// resolved, the missing rest appended lexically.
pub(crate) fn resolve_lenient(path: &Path) -> std::io::Result<PathBuf> {
    let abs = std::path::absolute(path)?;
    let mut folded = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                folded.pop();
            }
            other => folded.push(other),
        }
    }
    let mut existing = folded.as_path();
    let mut rest = Vec::new();
    while !existing.exists() {
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                existing = parent;
            }
            _ => break,
        }
    }
    let mut out = std::fs::canonicalize(existing)?;
    for name in rest.into_iter().rev() {
        out.push(name);
    }
    Ok(out)
}

/// Whether the active config home is the default profile's.
///
/// `CLAUDE_CONFIG_DIR` pointed at the default profile is still the default
/// profile, so this keys on where the path resolves rather than on the
/// variable being set; resolution also collapses symlinks. Unresolvable paths
/// answer false: treating an unknown profile as the default is what licenses
/// reading another account's credential.
pub fn active_profile_is_default(env: &Env) -> bool {
    match (
        resolve_lenient(&claude_config_home(env)),
        resolve_lenient(&default_claude_config_home(env)),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Keychain services holding the OAuth credential for the active environment,
/// in try-order.
///
/// Claude (2.1.220 `getMacOsKeychainStorageServiceName`) sources secure storage
/// from `CLAUDE_SECURESTORAGE_CONFIG_DIR` when that is *defined*, else
/// `CLAUDE_CONFIG_DIR`; defined-but-empty selects the default secure store,
/// whose item is the unsuffixed one.
///
/// More than one name only for an explicit `CLAUDE_CONFIG_DIR` naming the
/// default profile: Claude hashes the exported string and so writes a
/// suffixed item there, but a user who has always used the default profile may
/// only have the unsuffixed one. A defined `CLAUDE_SECURESTORAGE_CONFIG_DIR`
/// gets no fallback: it names the only store claude reads for this environment.
///
/// The first name is the item claude reads for this environment, and the only
/// one cswap deletes. A second name is a read-only fallback.
pub fn active_oauth_keychain_services(env: &Env) -> Vec<String> {
    if let Some(secure) = env.var("CLAUDE_SECURESTORAGE_CONFIG_DIR") {
        if secure.is_empty() {
            return vec![CLAUDE_CODE_KEYCHAIN_SERVICE.into()];
        }
        return vec![keychain_service_name(&secure.to_string_lossy())];
    }
    let Some(config_dir) = env.var_nonempty("CLAUDE_CONFIG_DIR") else {
        return vec![CLAUDE_CODE_KEYCHAIN_SERVICE.into()];
    };
    let mut services = vec![keychain_service_name(&config_dir.to_string_lossy())];
    if active_profile_is_default(env) {
        services.push(CLAUDE_CODE_KEYCHAIN_SERVICE.into());
    }
    services
}

/// Whether the unsuffixed Keychain item is this environment's OAuth store.
///
/// The write may only touch `Claude Code-credentials` when claude resolves
/// that same item for this environment. Under any other profile it holds a
/// login cswap was not asked to touch, and the switch's outgoing backup reads
/// the active profile, so overwriting it destroys a refresh token that has no
/// copy anywhere. Keyed on the first name resolved, not on membership: an
/// explicit `CLAUDE_CONFIG_DIR` naming the default profile lists the unsuffixed
/// item only as a read fallback.
pub fn active_store_is_the_default_secure_store(env: &Env) -> bool {
    active_oauth_keychain_services(env)[0] == CLAUDE_CODE_KEYCHAIN_SERVICE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_name_matches_claude_code_derivation() {
        // python3: sha256(NFC(s)).hexdigest()[:8]
        assert_eq!(
            keychain_service_name("/Users/x/.claude-work"),
            "Claude Code-credentials-74ed04d5"
        );
        // NFC: a decomposed é hashes like the composed one.
        assert_eq!(
            keychain_service_name("/tmp/cafe\u{301}"),
            "Claude Code-credentials-0873cca0"
        );
        assert_eq!(
            keychain_service_name("/tmp/caf\u{e9}"),
            "Claude Code-credentials-0873cca0"
        );
    }

    #[test]
    fn posix_path_helpers_match_python() {
        assert_eq!(posix_dirname("/x/sessions/link"), "/x/sessions");
        assert_eq!(posix_dirname("/link"), "/");
        assert_eq!(posix_dirname("link"), "");
        assert_eq!(posix_normpath("/x/sessions/../space"), "/x/space");
        assert_eq!(posix_normpath("a//./b/.."), "a");
        assert_eq!(posix_normpath("../a"), "../a");
        assert_eq!(posix_normpath("//a"), "//a");
        assert_eq!(
            posix_join("/x/sessions", "../space"),
            "/x/sessions/../space"
        );
    }

    #[test]
    fn override_stands_alone_and_a_plain_dir_has_one_name() {
        assert_eq!(keychain_services("/nope", Some("svc")), vec!["svc"]);
        assert_eq!(
            keychain_services("/definitely/not/here", None),
            vec![keychain_service_name("/definitely/not/here")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_profile_also_answers_to_its_target() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let space = root.join("space");
        let sessions = root.join("sessions");
        std::fs::create_dir_all(&space).unwrap();
        std::fs::create_dir_all(&sessions).unwrap();

        let abs_link = sessions.join("abs");
        std::os::unix::fs::symlink(&space, &abs_link).unwrap();
        let link = abs_link.to_str().unwrap();
        assert_eq!(
            keychain_services(link, None),
            vec![
                keychain_service_name(link),
                keychain_service_name(space.to_str().unwrap())
            ]
        );

        let rel_link = sessions.join("rel");
        std::os::unix::fs::symlink("../space", &rel_link).unwrap();
        let link = rel_link.to_str().unwrap();
        let raw = format!("{}/../space", sessions.display());
        assert_eq!(
            keychain_services(link, None),
            vec![
                keychain_service_name(link),
                keychain_service_name(space.to_str().unwrap()),
                keychain_service_name(&raw),
            ]
        );
    }
}
