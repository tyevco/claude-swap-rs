//! One-time, run-once data migrations. Ports `migrations.py`.
//!
//! A small home for compatibility migrations, so they stay out of the switch,
//! read and write flow. Each migration:
//!
//! - is idempotent and self-guarded (safe to run twice, safe when the state
//!   file is missing or corrupt);
//! - returns `Ok(true)` when it completed (the runner records it as applied);
//! - returns `Ok(false)` when it was skipped or not applicable (nothing is
//!   recorded, so a later-restored backup can still trigger it);
//! - returns an error ([`Error::Migration`] for a partial failure) when it did
//!   not finish: the runner logs it and leaves it unmarked so the next run
//!   retries.
//!
//! Applied migrations are tracked in `<backup_dir>/.migrations.json`:
//!
//! ```json
//! {"version": 1, "applied": {"macos_keyring_to_security": "<iso-timestamp>"}}
//! ```
//!
//! [`run_migrations`] runs once at switcher construction
//! ([`Switcher::new`]); once the state file records a migration it costs one
//! small file read and never touches the source backend again.
//!
//! The legacy `~/.claude-swap-backup` to XDG move is not one of these: the
//! switcher runs it before anything else ([`crate::paths::migrate_legacy_backup_dir`]).

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{Map, Value};

use crate::models::get_timestamp;
use crate::switcher::{KEYRING_SERVICE, Switcher};
use crate::{Error, Platform, Result};

pub const STATE_FILENAME: &str = ".migrations.json";
pub const STATE_VERSION: i64 = 1;

/// How long a legacy read waits for a person to answer the Keychain
/// permission window: time to type the login password and click. See
/// [`migrate_macos_keyring_to_security`].
pub const PROMPT_WAIT: Duration = Duration::from_secs(60);

/// A migration: `Ok(true)` completed, `Ok(false)` skipped, an error not
/// finished.
pub type Migration = fn(&Switcher) -> Result<bool>;

/// The registry, in run order. Retired ids stay valid in an old state file
/// (`windows_keyring_to_files`, the Credential Manager to files move that
/// needed the `keyring` library) and are carried along.
pub const MIGRATIONS: &[(&str, Migration)] = &[(
    "macos_keyring_to_security",
    migrate_macos_keyring_to_security,
)];

fn state_path(sw: &Switcher) -> std::path::PathBuf {
    sw.backup_dir.join(STATE_FILENAME)
}

/// The `{migration_id: timestamp}` map; empty when the state file is missing
/// or corrupt, so a corrupt file can never block a migration for good.
pub fn load_applied(sw: &Switcher) -> Map<String, Value> {
    let Ok(text) = std::fs::read_to_string(state_path(sw)) else {
        return Map::new();
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(mut data)) => match data.remove("applied") {
            Some(Value::Object(applied)) => applied,
            _ => Map::new(),
        },
        _ => Map::new(),
    }
}

/// Record `migration_id` as applied, keeping every earlier entry. Written
/// atomically (0600 temp beside the target, rename) like every other state
/// file; it holds no secrets, the mode simply matches.
fn mark_applied(sw: &Switcher, migration_id: &str) -> Result<()> {
    let mut applied = load_applied(sw);
    applied.insert(migration_id.into(), Value::String(get_timestamp(&sw.env)));
    let mut data = Map::new();
    data.insert("version".into(), STATE_VERSION.into());
    data.insert("applied".into(), Value::Object(applied));
    crate::settings::atomic_write_json(&sw.env, &state_path(sw), &data)
}

/// Run every not-yet-applied migration. Never fails.
///
/// A no-op on a fresh install (the backup directory does not exist yet, and
/// stays that way) and once the state file records every migration. A
/// failing migration is logged and left unmarked so it retries next run; it
/// must never abort switcher construction.
pub fn run_migrations(sw: &Switcher) {
    if !sw.backup_dir.exists() {
        return;
    }
    let applied = load_applied(sw);
    for (migration_id, migrate) in MIGRATIONS {
        if applied.contains_key(*migration_id) {
            continue;
        }
        match migrate(sw) {
            Err(e) => {
                log::warn!("Migration {migration_id} did not complete (will retry): {e}");
            }
            Ok(false) => {}
            Ok(true) => {
                if let Err(e) = mark_applied(sw, migration_id) {
                    log::warn!(
                        "Migration {migration_id} ran but recording it failed \
                         (will re-run next time): {e}"
                    );
                }
            }
        }
    }
}

fn is_keychain_error(e: &Error) -> bool {
    matches!(
        e,
        Error::Keychain(_) | Error::KeychainTimeout(_) | Error::KeychainBackedOff(_)
    )
}

/// Move macOS backup credentials from the legacy `keyring` service
/// ([`KEYRING_SERVICE`], `claude-code`) to the `security` service
/// (`claude-swap`).
///
/// macOS stores per-account backups in the Keychain through the `security`
/// tool under `claude-swap` (see [`crate::macos_keychain`]). Versions before
/// 0.19 stored them through the third-party `keyring` library under
/// `claude-code`. Source and destination are different services, so old and
/// new items coexist during a write, verify, delete sequence: there is no
/// window in which the credential exists in neither.
///
/// The legacy items are read and deleted through `security` too
/// ([`crate::Env::keychain`]). Reading the secret of an item another app
/// created goes through the item's ACL and may prompt once; deleting does not
/// consult the ACL, so the cleanup never prompts. A failed delete leaves a
/// harmless orphan behind (logged; `purge` sweeps it up).
///
/// The prompt asks for the login password, and under the default `security`
/// bound the read is usually killed before a person has answered: the window
/// closes with it on macOS 15.7.7 (issue #589) and stays open with no reader
/// left on 27.2.1 (measured). When a person is running the command
/// (`sw.interactive`) and an attribute-only lookup finds the legacy item, the
/// read is announced on stderr and waits [`PROMPT_WAIT`] instead. The lookup
/// only chooses the bound: an item it does not find is still read, under the
/// default bound, and that read decides whether the item is absent. A prompt
/// left unanswered ends the attempt, so an unattended terminal waits once per
/// run, not once per account; accounts already moved stay moved and the rest
/// retry on the next run. Every other caller keeps the default bound.
///
/// `Ok(true)` on macOS once every account is accounted for (including the
/// "already migrated" and "nothing to do" cases); `Ok(false)` off macOS or
/// when there is no readable roster yet. [`Error::Migration`] when any
/// account could not be relocated safely, so the runner retries.
pub fn migrate_macos_keyring_to_security(sw: &Switcher) -> Result<bool> {
    if sw.env.platform != Platform::MacOs {
        return Ok(false);
    }
    if !sw.sequence_file.exists() {
        return Ok(false); // No managed accounts yet: a later restore migrates.
    }
    // A corrupt roster is never marked applied: whoever repairs or restores
    // it must still get the migration.
    let Ok(Some(data)) = sw.get_sequence_data() else {
        return Ok(false);
    };
    let accounts: Vec<(String, String)> = data
        .get("accounts")
        .and_then(Value::as_object)
        .map(|a| {
            a.iter()
                .map(|(num, info)| {
                    let email = info
                        .get("email")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    (num.clone(), email.to_owned())
                })
                .collect()
        })
        .unwrap_or_default();
    if accounts.is_empty() {
        return Ok(true); // A readable roster with nothing to migrate.
    }

    // Anything already in the security service is done. New installs and
    // already-migrated users have every account there, so they never touch
    // the legacy service. On a retry this narrows the work to the accounts
    // that failed last time.
    //
    // The security service is read directly, not through the `.enc`-wins
    // backup read: this migration's job is the Keychain, so a fallback `.enc`
    // must not count as "already migrated". A down Keychain is not "nothing
    // to migrate": defer and retry.
    let mut pending = Vec::new();
    for (num, email) in &accounts {
        match sw.store().kc_read_backup(num, email, false) {
            Ok(v) if !v.is_empty() => {}
            Ok(_) => pending.push((num.clone(), email.clone())),
            Err(e) if is_keychain_error(&e) => {
                return Err(Error::Migration(format!(
                    "Keychain unavailable, deferring macOS keyring migration: {e}"
                )));
            }
            Err(e) => return Err(e),
        }
    }
    if pending.is_empty() {
        return Ok(true);
    }

    // account-None-<email> maps to a slot only when its email is unique.
    let mut email_counts: HashMap<&str, usize> = HashMap::new();
    for (_, email) in &accounts {
        *email_counts.entry(email.as_str()).or_default() += 1;
    }

    let mut legacy = LegacyItems {
        sw,
        announced: false,
        unanswered: false,
        timed_out: false,
    };
    let mut migrated = 0;
    let mut failed = 0;
    for (num, email) in &pending {
        if legacy.unanswered {
            failed += 1; // not attempted; the next run retries it
            continue;
        }
        let canonical = format!("account-{num}-{email}");
        let none_user = format!("account-None-{email}");
        let unique = num != "None" && email_counts[email.as_str()] == 1;

        // Pick a source; the canonical item wins.
        let Some(mut creds) = legacy.read(&canonical) else {
            failed += 1;
            continue;
        };
        let mut source = &canonical;
        if creds.is_empty() && unique {
            let Some(other) = legacy.read(&none_user) else {
                failed += 1;
                continue;
            };
            if !other.is_empty() {
                creds = other;
                source = &none_user;
            }
        }
        if creds.is_empty() {
            // Nothing in the legacy service for this slot (added on the new
            // version, or an ambiguous account-None left alone): benign.
            continue;
        }

        // Write and verify before deleting the source. Keychain-only
        // helpers: the target is the security service, never an `.enc`.
        let written = sw
            .store()
            .kc_write_backup(num, email, &creds)
            .and_then(|()| sw.store().kc_read_backup(num, email, false));
        let readback = match written {
            Ok(v) => v,
            Err(e) => {
                log::warn!(
                    "macos_keyring_to_security: write/read-back for {canonical} failed: {e}"
                );
                // A partial security item must not shadow the intact legacy
                // entry. Drop it; the retry rewrites it.
                sw.store().delete_backup_keychain_quiet(num, email);
                failed += 1;
                continue;
            }
        };
        if readback != creds {
            log::warn!(
                "macos_keyring_to_security: read-back mismatch for {canonical}; discarding \
                 the security item and leaving the legacy entry in place"
            );
            sw.store().delete_backup_keychain_quiet(num, email);
            failed += 1;
            continue;
        }

        // Safely in the security service: remove the legacy source and, when
        // the email is unique, its stale account-None duplicate. An ambiguous
        // account-None (shared email) is left alone; purge sweeps it.
        legacy.delete(source);
        if source != &none_user && unique {
            legacy.delete(&none_user);
        }
        migrated += 1;
    }

    if migrated > 0 {
        sw.console.err_line(&format!(
            "claude-swap: migrated {migrated} macOS credential(s) from the legacy keyring \
             service into the Keychain via security"
        ));
    }
    if failed > 0 {
        let hint = if legacy.timed_out {
            ". If macOS showed a Keychain permission window, run `cswap list` in a terminal \
             and approve it (login password, then \"Always Allow\")"
        } else {
            ""
        };
        return Err(Error::Migration(format!(
            "{failed} account(s) could not be migrated to the security service; will retry \
             on next run{hint}"
        )));
    }
    Ok(true)
}

/// Reads and deletes of the legacy service's items, with the state one
/// migration run keeps about the permission window.
struct LegacyItems<'a> {
    sw: &'a Switcher,
    announced: bool,
    /// A prompt went unanswered: stop reading for this run.
    unanswered: bool,
    timed_out: bool,
}

impl LegacyItems<'_> {
    /// A legacy item's value, `""` when absent, `None` when the read failed
    /// (logged). A failed read (a locked Keychain) is a real failure, never
    /// "nothing to migrate".
    fn read(&mut self, username: &str) -> Option<String> {
        let keychain = &self.sw.env.keychain;
        let prompted = self.sw.interactive && keychain.exists(KEYRING_SERVICE, username);
        let result = if prompted {
            if !self.announced {
                self.announced = true;
                self.sw.console.err_line(&format!(
                    "claude-swap: moving saved logins from an older version. macOS may ask \
                     for your login password for each one: enter it and choose \"Always \
                     Allow\" (waiting up to {} s)",
                    PROMPT_WAIT.as_secs()
                ));
            }
            keychain.get_waiting(KEYRING_SERVICE, username, PROMPT_WAIT)
        } else {
            keychain.get(KEYRING_SERVICE, username)
        };
        match result {
            Ok(value) => Some(value.unwrap_or_default()),
            Err(e) => {
                log::warn!("macos_keyring_to_security: read of {username} failed: {e}");
                if matches!(e, Error::KeychainTimeout(_)) {
                    self.timed_out = true;
                    if prompted {
                        self.unanswered = true;
                    }
                }
                None
            }
        }
    }

    /// Best-effort removal of a legacy item: the copy is already verified, so
    /// a leftover is harmless cruft that `purge` sweeps up. An absent item
    /// counts as removed.
    fn delete(&self, username: &str) {
        if let Err(e) = self.sw.env.keychain.delete(KEYRING_SERVICE, username) {
            log::warn!(
                "macos_keyring_to_security: legacy keyring entry {username} was left behind \
                 (delete failed: {e}); harmless — remove manually or via purge"
            );
        }
    }
}

#[cfg(test)]
mod tests;
