//! Session mode: run Claude Code as a stored account in one terminal. Ports
//! `session.py`.
//!
//! `cswap run NUM|EMAIL` launches Claude Code with `CLAUDE_CONFIG_DIR`
//! pointing at a persistent per-account profile under
//! `<backup_dir>/sessions/<num>-<email-slug>/`, leaving the default
//! `~/.claude/` login (and every other terminal, plus the VS Code extension)
//! untouched. `CLAUDE_CONFIG_DIR` fully isolates Claude Code's config and
//! credential lookup; on macOS Claude Code hashes the (NFC-normalised) value
//! into its Keychain service name, so each profile gets its own Keychain item.
//!
//! Profiles are seeded with a plaintext `.credentials.json`, on macOS too: the
//! plaintext file is Claude Code's only credential mechanism on Linux (a stable
//! contract), and Claude Code migrates it into its hashed Keychain item on
//! first write. cswap never writes that item: it would couple cswap to Claude
//! Code's internal storage format and naming, where a mismatch is a hard
//! "logged out" instead of a harmless stale item. cswap reads it, and deletes
//! it when the profile is re-seeded or goes away (its service name hashes the
//! profile path, so once the directory is gone nothing could name it again).
//!
//! Sharing: by default the user's `settings.json`, `keybindings.json`,
//! `CLAUDE.md`, `skills/`, `commands/`, `agents/` and `rules/` follow them into
//! the profile as links. Claude Code's settings writer detects a symlink and
//! writes through to the target, so an in-session `/config` lands in
//! `~/.claude`. On macOS and Linux every item is a symlink. On Windows a
//! directory is a junction, which any user may create, and a file is a symlink
//! when the process may create one (Developer Mode, or an elevated terminal),
//! otherwise a copy re-synced on every launch. A manifest
//! ([`SHARE_MANIFEST`]) records what cswap created, so removal never touches
//! user data.
//!
//! History sharing (on by default; `--no-share-history` or
//! `run.shareHistory false` turns it off) also links `projects/` (transcripts,
//! what `claude --resume` lists) and `history.jsonl` (prompt history) from
//! `~/.claude`, so all accounts see one conversation history. By link only,
//! never by copy, which would fork history rather than share it: on Windows
//! without a symlink privilege `projects/` is still shared (a junction) and
//! `history.jsonl` stays the account's own, which the launch says once. History
//! the profile already holds is merged into `~/.claude` first, so nothing
//! disappears from `--resume`. A file that differs on both sides is never
//! deleted: the copy not kept is parked under `<backup_dir>/history-conflicts/`.
//!
//! Junctions are not symlinks to the standard library, so every "is this a
//! link cswap made" test is [`crate::fsutil::is_link`], and the merge walks a
//! profile's history without looking through a link (`history_tree`).
//!
//! Layout: this file holds the module-level helpers (paths, the stale marker,
//! profile credential and identity reads, liveness, the history-merge file
//! helpers). [`SessionManager`] is split by concern: `manager` (the launch,
//! bootstrap and validation), `share` (linking shared items), `mcp` (the
//! `mcpServers` mirror) and `history` (merging a profile's own history).
//! `keychain_service_name` and `_keychain_services` live in
//! [`crate::credentials::services`].
//!
//! ## Deliberate differences from the Python
//!
//! - The launch returns the child's exit code instead of exiting: on POSIX the
//!   default [`Executor`] replaces the process (`exec`), so only a failure
//!   returns; on Windows it runs Claude Code, waits, and returns its code (130
//!   after a Ctrl+C). The CLI exits with what it gets. The executor is
//!   injectable ([`SessionManager::with_executor`]).
//! - Output goes to the switcher's [`crate::switcher::Console`]; the CLI hands
//!   `cswap run` a console whose "stdout" is stderr, because stdout is
//!   Claude Code's (`cli._run_launch`).

mod history;
mod manager;
mod mcp;
mod share;
#[cfg(test)]
mod tests;

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value};
use unicode_normalization::UnicodeNormalization;

pub use manager::{Executor, Launch, RunOptions, SessionManager, exec_launch};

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

/// Items mirrored from `~/.claude` into profiles when sharing is on.
///
/// Deliberately excludes anything account- or instance-scoped: `plugins/`,
/// `sessions/`, `ide/`, `.claude.json`, `.credentials.json`, `statsig/` and
/// other telemetry. `projects/` and `history.jsonl` are shared too, but as
/// [`HISTORY_ITEMS`], with their own switch and rules. `.claude.json` stays
/// excluded as a file; its one user-scoped key, top-level `mcpServers`, is
/// mirrored separately.
pub const SHARED_ITEMS: [&str; 7] = [
    "settings.json",
    "keybindings.json",
    "CLAUDE.md",
    "skills",
    "commands",
    "agents",
    "rules",
];

/// Conversation-history items, linked unless history sharing is off. Always by
/// link, never by copy: a copy would fork history, not share it.
pub const HISTORY_ITEMS: [&str; 2] = ["projects", "history.jsonl"];

/// The shared names that are directories. Known by name rather than by looking
/// at `~/.claude`, because a history item may be linked before it exists there,
/// and the kind decides the link on Windows: a directory gets a junction, which
/// needs no privilege; a file needs a symlink, which does.
pub(crate) const DIR_ITEMS: [&str; 5] = ["skills", "commands", "agents", "rules", "projects"];

/// Records which entries in a profile cswap created, so `--no-share` and
/// re-syncs only ever remove cswap-managed links or copies, never user data.
pub const SHARE_MANIFEST: &str = ".cswap-shared.json";

/// The user-scope MCP key mirrored from the default profile's `.claude.json`.
pub const MCP_KEY: &str = "mcpServers";

/// Adoption marker: this profile's `mcpServers` is (or was) mirrored. Gates
/// both the one-time migration stash and `--no-share`'s removal of the key, so
/// session-local definitions from before mirroring are never silently lost.
pub const MCP_MIRROR_MARKER: &str = ".cswap-mcp-mirror-v1";

/// One-time migration stash: session-local MCP definitions displaced by the
/// first mirror land here (write-once) instead of vanishing.
pub const MCP_DISPLACED_STASH: &str = ".cswap-mcp-displaced.json";

/// The one lock every history migration takes.
///
/// It lives IN the shared destination (`~/.claude`), the only place every
/// launch that can merge into that tree agrees on: on Linux the backup root
/// follows `XDG_DATA_HOME`, so two cswap stores can share one `~/.claude`, and
/// a lock inside either store is invisible to the other. Never deleted, not
/// even by purge: unlinking a locked file lets a newcomer create a fresh one
/// and hold "the" lock next to a process still holding the old inode. The name
/// is shared with Python cswap, so both serialise on the same file.
pub const MIGRATION_LOCK: &str = ".cswap-history-migration.lock";

/// While a profile's own history is merged into `~/.claude`, the link that
/// will replace it already stands beside it under this suffix, made before
/// anything moves and renamed into place after. One left behind by an
/// interrupted launch is a link and holds nothing; the next launch removes it.
pub(crate) const STAGED_LINK_SUFFIX: &str = ".cswap-link-staging";

/// How long a launch waits for the migration lock only to clear such a
/// leftover. A busy lock means a migration is under way and the "leftover" may
/// be its live staging link, so the wait is short and giving up is fine.
pub(crate) const STAGED_CLEANUP_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// Variables that make Claude Code bypass account OAuth entirely (verified
/// against Claude Code 2.1.175).
///
/// Dropped from the auth-status probe (they would fake "logged in" for the
/// wrong reason) and scrubbed from the session launch with a warning: `cswap
/// run N` is an explicit request for account N, so an exported API key must not
/// silently hijack the session. The same-account fast path (plain claude,
/// untouched environment) does not scrub.
pub const AUTH_OVERRIDE_ENV_VARS: [&str; 5] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
];

/// `claude auth status` is a local check (no API call) but spawns the full CLI.
pub(crate) const AUTH_STATUS_TIMEOUT: Duration = Duration::from_secs(10);

/// The bootstrap holds the account lock across auth-status probes, so it
/// needs more headroom than the 10 s acquire of the switch paths.
pub(crate) const BOOTSTRAP_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// A migration moves every transcript in a profile, so it waits longer than
/// the bootstrap for a peer to finish rather than bail and leave a half state.
pub(crate) const MIGRATION_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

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

/// Whether a profile's credential material is anything but definitely absent.
///
/// An existence test for the validation-timeout fallback, not a read: `false`
/// only when every store is positively empty: no readable plaintext seed and
/// (on macOS) a Keychain miss. An unreadable Keychain (locked, denied,
/// `security` timing out under the same load that timed out the probe) is
/// indeterminate and leans present: the profile may hold the freshest
/// generation of the account's token family, and re-bootstrapping over it
/// would start by deleting that item. [`read_session_credentials`] is unsuited
/// by design: its error-to-plaintext fallback erases exactly this distinction.
pub(crate) fn may_have_credential_material(env: &Env, session_dir: &Path) -> bool {
    if std::fs::read_to_string(session_dir.join(".credentials.json")).is_ok_and(|s| !s.is_empty()) {
        return true;
    }
    if env.platform != Platform::MacOs {
        return false;
    }
    let account = keychain_account_name(env);
    for service in keychain_services(&session_dir.to_string_lossy(), None) {
        match env.keychain.get(&service, &account) {
            Err(_) => return true, // unreadable is not absent: preserve the profile
            Ok(Some(_)) => return true,
            Ok(None) => {}
        }
    }
    false
}

/// What local artifacts say about a profile without running the probe.
///
/// Asked by the reuse check and by the post-bootstrap check, which must not
/// fail a launch over a probe that merely did not answer. Not consulted for
/// "unreachable": there the question is whether `claude` runs at all, and no
/// file on disk answers it.
pub(crate) fn artifacts_say_usable(env: &Env, session_dir: &Path, email: &str, org: &str) -> bool {
    may_have_credential_material(env, session_dir)
        && !session_identity_drifted(session_dir, email, org)
}

/// The environment for the auth-status probe: the caller's variables without
/// the auth overrides, with `CLAUDE_CONFIG_DIR` at the profile.
pub fn probe_env(
    env: &Env,
    session_dir: &Path,
) -> std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString> {
    let mut vars: std::collections::BTreeMap<_, _> = env
        .vars()
        .iter()
        .filter(|(k, _)| !AUTH_OVERRIDE_ENV_VARS.iter().any(|v| k.as_os_str() == *v))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    vars.insert(
        "CLAUDE_CONFIG_DIR".into(),
        session_dir.as_os_str().to_owned(),
    );
    vars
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

// ---------------------------------------------------------------------------
// File helpers for the history merge and the share sync.

/// The sandbox write guard as an `io::Error`, for the sync's I/O code paths
/// (Python's `OSError` handling).
pub(crate) fn guard(env: &Env, path: &Path) -> io::Result<()> {
    env.check_write(path)
        .map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied, e.to_string()))
}

/// `pathlib.Path.mkdir(parents=True)` with 0700 on every level it creates.
///
/// History directories must match Claude Code's own 0700 at every level, and a
/// plain recursive create applies a mode only where the platform default says.
pub(crate) fn mkdir_private(env: &Env, path: &Path) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut current = path;
    while !current.exists() {
        missing.push(current.to_path_buf());
        match current.parent() {
            Some(p) if !p.as_os_str().is_empty() => current = p,
            _ => break,
        }
    }
    for dir in missing.iter().rev() {
        guard(env, dir)?;
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Create an empty file with mode 0600 when it does not exist
/// (`Path.touch(mode=0o600)`).
pub(crate) fn touch_private(env: &Env, path: &Path) -> io::Result<()> {
    guard(env, path)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path).map(drop)
}

/// Every path under `root`, deepest first, without looking through a link.
///
/// A recursive directory walk follows a Windows junction as a plain
/// directory, and the merge moves what it is shown: through a junction someone
/// placed inside a profile's `projects/` it would carry off whatever that
/// junction leads to. So a link met on the way (junction or symlink, to a
/// directory or a file) ends the walk with an error naming it, before anything
/// has moved. The merge is of this profile's own files; a link holds none.
pub(crate) fn history_tree(root: &Path) -> io::Result<Vec<PathBuf>> {
    fn visit(dir: &Path, found: &mut Vec<PathBuf>) -> io::Result<()> {
        let mut children = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            children.push(entry?.path());
        }
        for path in children {
            if crate::fsutil::is_link(&path) {
                return Err(io::Error::other(format!(
                    "{} is a link, which a history merge never follows; move it out of the \
                     profile to share the rest",
                    path.display()
                )));
            }
            let is_dir = std::fs::symlink_metadata(&path)?.is_dir();
            found.push(path.clone());
            if is_dir {
                visit(&path, found)?;
            }
        }
        Ok(())
    }
    let mut found = Vec::new();
    visit(root, &mut found)?;
    found.sort();
    found.reverse();
    Ok(found)
}

/// Python's `str.splitlines()`: every line boundary it knows, without the
/// terminators. History lines are compared and re-joined exactly as Python
/// cswap does, so both versions merge one `history.jsonl` identically.
pub(crate) fn split_lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        let is_break = matches!(
            ch,
            '\n' | '\r'
                | '\u{0b}'
                | '\u{0c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if !is_break {
            continue;
        }
        lines.push(&text[start..i]);
        let mut end = i + ch.len_utf8();
        if ch == '\r'
            && let Some(&(j, '\n')) = chars.peek()
        {
            chars.next();
            end = j + 1;
        }
        start = end;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// The last ISO-8601 `timestamp` in a JSONL transcript, scanning backwards.
///
/// Claude Code closes nearly every transcript with untimestamped state lines
/// (`last-prompt`, `mode`, `ai-title`, `file-history-snapshot`), so reading
/// only the final line finds a timestamp in about 1% of real files. Values are
/// ISO-8601 Zulu with milliseconds, so lexical order is chronological.
pub(crate) fn last_timestamp(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    for line in split_lines(&text).into_iter().rev() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line)
            && let Some(Value::String(stamp)) = entry.get("timestamp")
            && !stamp.is_empty()
        {
            return Some(stamp.clone());
        }
    }
    None
}

/// Lines in a file; 0 when it cannot be read (so it never wins a tiebreak).
pub(crate) fn line_count(path: &Path) -> usize {
    let Ok(bytes) = std::fs::read(path) else {
        return 0;
    };
    let newlines = bytes.iter().filter(|&&b| b == b'\n').count();
    newlines + usize::from(bytes.last().is_some_and(|&b| b != b'\n'))
}

/// Whether the profile's `candidate` should replace the shared `target`.
///
/// A same-named pair is not the same session: a transcript that straddled an
/// un-share exists in both trees under one UUID with different content. Order,
/// applied in full so the outcome is deterministic: later last timestamp, then
/// having a timestamp at all, then more lines, then the incumbent. The loser
/// is parked either way, never dropped.
pub(crate) fn profile_copy_wins(target: &Path, candidate: &Path) -> bool {
    let target_stamp = last_timestamp(target);
    let candidate_stamp = last_timestamp(candidate);
    if target_stamp != candidate_stamp {
        return match (target_stamp, candidate_stamp) {
            (None, _) => true,
            (_, None) => false,
            (Some(t), Some(c)) => c > t,
        };
    }
    line_count(candidate) > line_count(target)
}

/// Whether the shared `target` already holds every byte of `candidate`.
///
/// True for a byte-identical pair, and for a target that merely continues the
/// candidate (an older snapshot of an append-only transcript is a prefix of
/// the newer one). Either way the profile's copy is a true duplicate, the one
/// collision that is safe to drop rather than park. Unreadable means unknown,
/// which is never "safe to drop".
pub(crate) fn adds_nothing(target: &Path, candidate: &Path) -> bool {
    let (Ok(c), Ok(t)) = (std::fs::metadata(candidate), std::fs::metadata(target)) else {
        return false;
    };
    if c.len() > t.len() {
        return false;
    }
    let (Ok(profile), Ok(shared)) = (std::fs::read(candidate), std::fs::read(target)) else {
        return false;
    };
    shared.starts_with(&profile)
}

/// `shutil.move`: a rename, or a copy and delete across filesystems.
pub(crate) fn move_path(env: &Env, src: &Path, dst: &Path) -> io::Result<()> {
    guard(env, src)?;
    guard(env, dst)?;
    match std::fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            if std::fs::symlink_metadata(src)?.is_dir() {
                copy_tree(env, src, dst)?;
                std::fs::remove_dir_all(src)
            } else {
                std::fs::copy(src, dst)?;
                std::fs::remove_file(src)
            }
        }
        Err(e) => Err(e),
    }
}

/// `shutil.copytree` (following links) or `shutil.copy2` for a file.
pub(crate) fn copy_tree(env: &Env, src: &Path, dst: &Path) -> io::Result<()> {
    guard(env, dst)?;
    if std::fs::metadata(src)?.is_dir() {
        std::fs::create_dir(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_tree(env, &entry.path(), &dst.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        std::fs::copy(src, dst)?;
        if let Ok(modified) = std::fs::metadata(src).and_then(|m| m.modified()) {
            let _ = std::fs::File::options()
                .write(true)
                .open(dst)
                .and_then(|f| f.set_modified(modified));
        }
        Ok(())
    }
}

/// A JSON object read from `path`; `None` for a missing, unreadable, non-UTF-8
/// or non-object file.
pub(crate) fn load_json_object(path: &Path) -> Option<Map<String, Value>> {
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str(&text).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}
