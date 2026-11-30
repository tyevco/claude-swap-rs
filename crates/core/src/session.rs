//! Session-mode profiles (`cswap run`): where a slot's profile lives, its
//! stale marker, and what can be read from it. Partially ports `session.py`.
//!
//! Only the module-level profile helpers the switcher needs are here
//! (`stale_marker_for` … `profile_is_quiescent`). `SessionManager` (the
//! bootstrap, history sharing, MCP mirroring and the launch itself) is not
//! ported yet. `keychain_service_name` and `_keychain_services` live in
//! [`crate::credentials::services`].
//!
//! cswap never writes a profile's hashed Keychain item: that stays Claude
//! Code's job. It reads it, and deletes it when the profile goes away (its
//! service name hashes the profile path, so once the directory is gone nothing
//! could name it again).

use std::path::{Path, PathBuf};

use serde_json::Value;
use unicode_normalization::UnicodeNormalization;

use crate::credentials::services::{keychain_service_name, keychain_services};
use crate::macos_keychain::keychain_account_name;
use crate::process_detection::{ClaudeSession, scan_sessions};
use crate::{Env, Error, Platform, Result};

/// The stale marker's suffix: a profile flagged for re-bootstrap once it is
/// no longer live.
pub const STALE_MARKER: &str = ".cswap-stale-credentials";

/// Where history migration parks the losing copy of a same-named transcript,
/// under the backup root. Never a delete: a UUID collision after an un-share
/// means two different halves of one session, not a duplicate.
pub const QUARANTINE_DIRNAME: &str = "history-conflicts";

/// Attempts of a strict (capture) Keychain read, mirroring the active store's.
const STRICT_KEYCHAIN_ATTEMPTS: u32 = 2;
const STRICT_KEYCHAIN_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(300);

/// Where a profile's stale marker is written: a SIBLING of the profile dir.
///
/// Not a child. One of the two writers is the fallback for a session-dir
/// invalidation that just failed, and the faults it exists for (EACCES on the
/// session dir, a read-only mount) are faults on that same directory. A child
/// marker would ask the very directory that denied the unlink to accept a
/// create. The parent (`<backup>/sessions/`) is cswap's.
pub fn stale_marker_for(session_dir: &Path) -> PathBuf {
    let name = session_dir
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    session_dir.with_file_name(format!(".{name}{STALE_MARKER}"))
}

/// Whether a profile is flagged for re-bootstrap. Both locations: the child
/// path is where an older cswap wrote the marker, and its pending re-bootstrap
/// must not be dropped. Read, never written.
pub fn is_session_stale(session_dir: &Path) -> bool {
    stale_marker_for(session_dir).exists() || session_dir.join(STALE_MARKER).exists()
}

/// Drop a profile's stale flag from both marker locations.
///
/// Each unlink tolerates its own failure (EACCES/EROFS, not only a missing
/// file), so a caller that just tolerated a denied dir is not stopped here.
/// Returns whether every marker is gone: reporting a removal that did not
/// happen would let the next run's stale arm re-fire on it forever.
pub fn clear_session_stale(env: &Env, session_dir: &Path) -> bool {
    let mut cleared = true;
    for marker in [
        stale_marker_for(session_dir),
        session_dir.join(STALE_MARKER),
    ] {
        if env.check_write(&marker).is_err() {
            cleared = false;
            continue;
        }
        match std::fs::remove_file(&marker) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => cleared = false,
        }
    }
    cleared
}

/// Flag a live session profile for re-bootstrap once it exits. Returns
/// whether the marker landed: the caller that reaches here because an
/// invalidation failed has no other record of it.
pub fn mark_session_stale(env: &Env, session_dir: &Path) -> bool {
    let marker = stale_marker_for(session_dir);
    if env.check_write(&marker).is_err() {
        return false;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&marker)
        .is_ok()
}

/// A filesystem-safe slug for an email address. Uniqueness comes from the
/// `<num>-` slot prefix of the session dir, so this only needs to be safe
/// (Windows-forbidden characters included), not injective.
pub fn slugify_email(email: &str) -> String {
    email
        .nfc()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || "._-".contains(ch) {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// A slot's session profile directory: `<backup>/sessions/<num>-<slug>`.
///
/// The profile itself holds Claude Code's own `sessions/<pid>.json` records,
/// so full paths look like `<backup>/sessions/2-user_x.com/sessions/1234.json`.
pub fn session_dir_for(backup_dir: &Path, account_num: &str, email: &str) -> PathBuf {
    backup_dir
        .join("sessions")
        .join(format!("{account_num}-{}", slugify_email(email)))
}

/// Best-effort delete of a profile's hashed Keychain item. No-op off macOS.
///
/// Needed on profile removal: once the dir is gone the hashed name is
/// unrecoverable. `false` when the delete failed and the item may remain;
/// `true` when it is gone, was absent, or this is not macOS.
pub fn delete_macos_keychain_entry(env: &Env, session_dir: &Path) -> bool {
    if env.platform != Platform::MacOs {
        return true;
    }
    env.keychain
        .delete(
            &keychain_service_name(&session_dir.to_string_lossy()),
            &keychain_account_name(env),
        )
        .is_ok()
}

/// Best-effort read of a profile's *current* credential JSON.
///
/// Once a session has run, the profile, not the backup, holds the newest
/// generation of the account's token family: Claude Code rotates tokens in
/// place and nothing syncs them back. On macOS the rotated credential lives in
/// the profile's hashed Keychain item (which shadows the plaintext seed from
/// the moment Claude Code first writes it), elsewhere in `.credentials.json`.
pub fn read_session_credentials(env: &Env, session_dir: &Path) -> Option<String> {
    read_config_dir_credentials(env, &session_dir.to_string_lossy(), false, None)
        .ok()
        .flatten()
}

/// The same read for an arbitrary `CLAUDE_CONFIG_DIR` value.
///
/// Takes the raw string: Claude Code derives the Keychain service name from
/// the exported value verbatim, so a path round-trip that drops a trailing
/// slash or `./` would look up a name Claude Code never wrote.
///
/// `keychain_service` overrides the derived hashed name for the one profile
/// whose item is unsuffixed: the default profile, which Claude Code selects
/// with `CLAUDE_SECURESTORAGE_CONFIG_DIR` defined but empty.
///
/// `strict_keychain` is for capture (`add`): an unreadable Keychain (locked,
/// denied, timed out) is read once more and then fails with
/// [`Error::CredentialRead`] instead of falling back to the plaintext seed,
/// which may predate an in-profile `/login`. An absent item still falls back
/// either way: absence is Claude Code's own signal to read the file.
pub fn read_config_dir_credentials(
    env: &Env,
    config_dir: &str,
    strict_keychain: bool,
    keychain_service: Option<&str>,
) -> Result<Option<String>> {
    let directory = Path::new(config_dir);
    if !directory.is_dir() {
        return Ok(None);
    }
    if env.platform == Platform::MacOs {
        let account = keychain_account_name(env);
        'services: for service in keychain_services(config_dir, keychain_service) {
            let mut attempts = if strict_keychain {
                STRICT_KEYCHAIN_ATTEMPTS
            } else {
                1
            };
            let creds = loop {
                match env.keychain.get(&service, &account) {
                    Ok(v) => break v,
                    Err(e) => {
                        attempts -= 1;
                        if attempts > 0 {
                            env.clock.sleep(STRICT_KEYCHAIN_RETRY_DELAY);
                            continue;
                        }
                        if strict_keychain {
                            return Err(Error::CredentialRead(format!(
                                "Keychain entry for profile {config_dir} is unreadable \
                                 (locked or busy) — unlock the keychain and retry: {e}"
                            )));
                        }
                        // Best-effort: the plaintext seed is the next-best truth.
                        break 'services;
                    }
                }
            };
            if let Some(c) = creds.filter(|c| !c.is_empty()) {
                return Ok(Some(c));
            }
        }
    }
    // A missing or byte-corrupt file is "no readable credential material".
    Ok(std::fs::read_to_string(directory.join(".credentials.json")).ok())
}

/// The account identity a profile is logged in as: `(email, org_uuid)` from
/// its `.claude.json` `oauthAccount`, `""` for a missing org. `None` when no
/// identity is readable. An in-session `/login` can re-point it at another
/// account than the slot the profile was created for.
pub fn read_session_identity(session_dir: &Path) -> Option<(String, String)> {
    let text = std::fs::read_to_string(session_dir.join(".claude.json")).ok()?;
    let Ok(Value::Object(config)) = serde_json::from_str::<Value>(&text) else {
        return None;
    };
    let account = match config.get("oauthAccount") {
        None | Some(Value::Null) => return None,
        Some(Value::Object(a)) => a,
        Some(_) => return None,
    };
    let email = account
        .get("emailAddress")
        .and_then(Value::as_str)
        .filter(|e| !e.is_empty())?;
    let org = account
        .get("organizationUuid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Some((email.to_owned(), org.to_owned()))
}

/// Whether the profile is logged in as a *different* account than its slot.
///
/// The email must match; the org only when both sides have one. An unreadable
/// identity is NOT drift: missing metadata degrades to trusting the profile.
/// That is a read-side policy; adopting a profile's credential into the
/// backup requires [`read_session_identity`] to succeed on top of this.
pub fn session_identity_drifted(session_dir: &Path, email: &str, org_uuid: &str) -> bool {
    let Some((profile_email, profile_org)) = read_session_identity(session_dir) else {
        return false;
    };
    if profile_email != email {
        return true;
    }
    !profile_org.is_empty() && !org_uuid.is_empty() && profile_org != org_uuid
}

/// Live Claude Code instances for a profile, and how many records could not
/// be read. Every caller gates a destructive step, so the unreadable count
/// travels with the list.
pub fn scan_live_sessions(env: &Env, session_dir: &Path) -> (Vec<ClaudeSession>, usize) {
    if !session_dir.exists() {
        return (Vec::new(), 0);
    }
    scan_sessions(env, Some(session_dir))
}

/// Nothing runs against this profile, AND every record could be read.
pub fn profile_is_quiescent(env: &Env, session_dir: &Path) -> bool {
    let (sessions, unreadable) = scan_live_sessions(env, session_dir);
    sessions.is_empty() && unreadable == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_replaces_unsafe_characters() {
        assert_eq!(slugify_email("user+x@ex.com"), "user_x_ex.com");
        assert_eq!(slugify_email("a/b\\c:d"), "a_b_c_d");
        assert_eq!(slugify_email("ü@x.io"), "__x.io");
    }

    #[test]
    fn session_dir_is_slot_prefixed() {
        let p = session_dir_for(Path::new("/b"), "2", "user@x.com");
        assert_eq!(p, Path::new("/b/sessions/2-user_x.com"));
    }

    #[test]
    fn stale_marker_is_a_sibling_and_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        let dir = tmp.path().join("sessions").join("1-a");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            stale_marker_for(&dir),
            tmp.path()
                .join("sessions")
                .join(format!(".1-a{STALE_MARKER}"))
        );
        assert!(!is_session_stale(&dir));
        assert!(mark_session_stale(&env, &dir));
        assert!(is_session_stale(&dir));
        assert!(clear_session_stale(&env, &dir));
        assert!(!is_session_stale(&dir));
        // The legacy child location is honoured and cleared too.
        std::fs::write(dir.join(STALE_MARKER), "").unwrap();
        assert!(is_session_stale(&dir));
        assert!(clear_session_stale(&env, &dir));
        assert!(!is_session_stale(&dir));
    }

    #[test]
    fn identity_reads_and_drift() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert_eq!(read_session_identity(dir), None);
        assert!(!session_identity_drifted(dir, "a@x", ""));
        std::fs::write(
            dir.join(".claude.json"),
            r#"{"oauthAccount": {"emailAddress": "a@x", "organizationUuid": "o1"}}"#,
        )
        .unwrap();
        assert_eq!(
            read_session_identity(dir),
            Some(("a@x".into(), "o1".into()))
        );
        assert!(!session_identity_drifted(dir, "a@x", "o1"));
        assert!(!session_identity_drifted(dir, "a@x", ""));
        assert!(session_identity_drifted(dir, "a@x", "o2"));
        assert!(session_identity_drifted(dir, "b@x", "o1"));
        std::fs::write(dir.join(".claude.json"), "not json{{{").unwrap();
        assert_eq!(read_session_identity(dir), None);
    }

    #[test]
    fn config_dir_read_prefers_the_keychain_on_macos() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::MacOs);
        let dir = tmp.path().join("p");
        std::fs::create_dir_all(&dir).unwrap();
        let raw = dir.to_string_lossy().into_owned();
        assert_eq!(
            read_config_dir_credentials(&env, &raw, true, None).unwrap(),
            None
        );
        std::fs::write(dir.join(".credentials.json"), "seed").unwrap();
        assert_eq!(
            read_session_credentials(&env, &dir).as_deref(),
            Some("seed")
        );
        env.keychain
            .set(
                &keychain_service_name(&raw),
                &keychain_account_name(&env),
                "rotated",
            )
            .unwrap();
        assert_eq!(
            read_session_credentials(&env, &dir).as_deref(),
            Some("rotated")
        );
        assert!(delete_macos_keychain_entry(&env, &dir));
        assert_eq!(
            read_session_credentials(&env, &dir).as_deref(),
            Some("seed")
        );
    }
}
