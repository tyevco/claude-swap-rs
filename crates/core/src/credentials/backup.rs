//! Per-account backups and their retained `.prev` generation.
//!
//! Two backends: base64 `.enc` files under `credentials/`
//! (`.creds-<num>-<email>.enc`) and, on macOS while the Keychain is usable,
//! service `claude-swap`, account `account-<num>-<email>`. Reads are
//! `.enc`-wins on macOS: a fallback file (written while the Keychain was
//! unusable) beats a possibly-stale Keychain copy, so a successful Keychain
//! write deletes the `.enc` (correctness-critical, not best-effort).
//!
//! One previous generation per slot is retained before an overwrite
//! (`.enc.prev`, or `account-<num>-<email>.prev`), routed like the backup
//! itself: a Mac whose credentials live in the Keychain never grows a
//! plaintext copy for recovery. Retention is best-effort defense in depth;
//! the primary boundary is the switch-time provenance check and the
//! unclaimed stash.

use std::io;
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::{GeneralPurpose, GeneralPurposeConfig};

use super::{
    BACKUP_READ_CACHE_TTL, CredentialStore, Generation, SECURITY_SERVICE, ensure_private_dir,
};
use crate::fsutil::{self, WriteOptions};
use crate::{Error, Result};

/// Base64 as Python's `b64decode(validate=True)`: the standard alphabet with
/// padding required, and non-zero trailing bits accepted.
const B64: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
);

pub(crate) fn b64_encode(s: &str) -> String {
    B64.encode(s.as_bytes())
}

/// Decode a stored base64 credential: ASCII whitespace stripped, then strict
/// base64, then UTF-8. `None` for corrupt content.
pub(crate) fn b64_decode(raw: &[u8]) -> Option<String> {
    let trimmed = raw.trim_ascii();
    let bytes = B64.decode(trimmed).ok()?;
    String::from_utf8(bytes).ok()
}

fn remove_if_exists(env: &crate::Env, path: &Path) -> Result<()> {
    if path.exists() {
        env.check_write(path)?;
        std::fs::remove_file(path)?;
    }
    Ok(())
}

impl CredentialStore {
    pub fn backup_enc_path(&self, account_num: &str, email: &str) -> PathBuf {
        self.layout
            .credentials_dir
            .join(format!(".creds-{account_num}-{email}.enc"))
    }

    pub fn backup_username(account_num: &str, email: &str) -> String {
        format!("account-{account_num}-{email}")
    }

    pub fn prev_backup_path(&self, account_num: &str, email: &str) -> PathBuf {
        self.layout
            .credentials_dir
            .join(format!(".creds-{account_num}-{email}.enc.prev"))
    }

    pub fn prev_backup_username(account_num: &str, email: &str) -> String {
        format!("{}.prev", Self::backup_username(account_num, email))
    }

    /// `sequence.json`'s (inode, mtime ns, size), `None` when it cannot be
    /// stat'ed. Every registry write replaces the file; the mtime alone can
    /// repeat within one coarse tick, the new inode and size tell those apart.
    pub(super) fn registry_generation(&self) -> Option<Generation> {
        let m = std::fs::metadata(&self.layout.sequence_file).ok()?;
        let mtime_ns = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i128)
            .unwrap_or(0);
        #[cfg(unix)]
        let ino = std::os::unix::fs::MetadataExt::ino(&m);
        #[cfg(not(unix))]
        let ino = 0;
        Some((ino, mtime_ns, m.len()))
    }

    /// Forget every cached backup read. The epoch bump voids a fill that was
    /// mid-read when the drop landed.
    pub(super) fn drop_backup_read_cache(&self) {
        let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        c.entries.clear();
        c.epoch += 1;
    }

    /// Read a backup from the Keychain only. `""` when absent; an error on a
    /// Keychain failure.
    ///
    /// Inside the failure cooldown it returns [`Error::KeychainBackedOff`]
    /// without spawning `security`: backup reads were the one path that kept
    /// probing a locked login Keychain (31 spawns per 3 s TUI tick, each a
    /// killed unlock dialog). A pinned file mode has no deadline, so it never
    /// blocks backup reads.
    ///
    /// `cached` serves the value from a per-slot cache for up to
    /// [`BACKUP_READ_CACHE_TTL`]: for display and eligibility reads only.
    /// Anything whose bytes are POSTed, written, activated or compared to
    /// decide a write reads fresh. Successes only are cached; the cache drops
    /// after every own write or delete of a backup item and whenever
    /// `sequence.json` changes.
    pub(super) fn kc_read_backup(
        &self,
        account_num: &str,
        email: &str,
        cached: bool,
    ) -> Result<String> {
        let key = (account_num.to_owned(), email.to_owned());
        let now = self.now();
        let mut epoch = 0;
        if cached {
            let generation = self.registry_generation();
            let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if generation != c.generation {
                c.entries.clear();
                c.epoch += 1;
                c.generation = generation;
            }
            if let Some((value, read_at)) = c.entries.get(&key)
                && now.duration_since(*read_at).unwrap_or_default() < BACKUP_READ_CACHE_TTL
            {
                return Ok(value.clone());
            }
            epoch = c.epoch;
        }
        {
            let mut s = self.state();
            if let Some(deadline) = s.disabled_until
                && now < deadline
            {
                if s.backoff_announced_until != Some(deadline) {
                    s.backoff_announced_until = Some(deadline);
                    log::info!(
                        "Keychain backed off after a failure: backup reads report unreadable \
                         for up to {:.0} s instead of probing",
                        deadline
                            .duration_since(now)
                            .unwrap_or_default()
                            .as_secs_f64()
                    );
                }
                return Err(Error::KeychainBackedOff(
                    "backup read skipped: the Keychain is backed off after a recent failure".into(),
                ));
            }
        }
        let user = Self::backup_username(account_num, email);
        let value = self
            .kc_call(|k| k.get(SECURITY_SERVICE, &user))?
            .unwrap_or_default();
        if cached {
            let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if epoch == c.epoch {
                c.entries.insert(key, (value.clone(), now));
            }
        }
        Ok(value)
    }

    /// Write a backup to the Keychain only. The cache drops after the op,
    /// never before (a cached miss could otherwise store the old item), and
    /// also after a failure, which may still have changed the item.
    pub(super) fn kc_write_backup(
        &self,
        account_num: &str,
        email: &str,
        credentials: &str,
    ) -> Result<()> {
        let user = Self::backup_username(account_num, email);
        let r = self.kc_call(|k| k.set(SECURITY_SERVICE, &user, credentials));
        self.drop_backup_read_cache();
        r
    }

    pub(super) fn kc_delete_backup(&self, account_num: &str, email: &str) -> Result<()> {
        let user = Self::backup_username(account_num, email);
        let r = self.kc_call(|k| k.delete(SECURITY_SERVICE, &user));
        self.drop_backup_read_cache();
        r
    }

    pub(super) fn delete_backup_keychain_quiet(&self, account_num: &str, email: &str) {
        if let Err(e) = self.kc_delete_backup(account_num, email) {
            log::warn!("Failed to delete credentials from Keychain: {e}");
        }
    }

    /// Atomically write a base64 credential file (0600), creating `credentials/`.
    pub(super) fn atomic_b64_write(&self, target: &Path, credentials: &str) -> Result<()> {
        ensure_private_dir(&self.env, &self.layout.credentials_dir)?;
        fsutil::atomic_write_text(
            &self.env,
            target,
            &b64_encode(credentials),
            WriteOptions::default(),
        )
    }

    pub(super) fn write_backup_enc(
        &self,
        account_num: &str,
        email: &str,
        credentials: &str,
    ) -> Result<()> {
        self.atomic_b64_write(&self.backup_enc_path(account_num, email), credentials)
    }

    /// Stop a leftover `.enc` from shadowing a just-written Keychain backup:
    /// delete it; if that fails rewrite it with the same credential; if that
    /// fails too, return the error rather than serve a stale one.
    pub(super) fn reconcile_enc_after_keychain_write(
        &self,
        account_num: &str,
        email: &str,
        credentials: &str,
    ) -> Result<()> {
        let enc = self.backup_enc_path(account_num, email);
        if !enc.exists() {
            return Ok(());
        }
        match self
            .env
            .check_write(&enc)
            .and_then(|()| std::fs::remove_file(&enc).map_err(Error::from))
        {
            Ok(()) => return Ok(()),
            Err(e) => log::warn!(
                "Could not delete .enc after Keychain backup write ({e}); rewriting it with \
                 the fresh credentials to keep both consistent"
            ),
        }
        self.write_backup_enc(account_num, email, credentials)
    }

    /// Read a slot's backup; `""` when missing. Sets `*failed` when a read
    /// failed rather than found nothing.
    pub(super) fn read_account_credentials_into(
        &self,
        account_num: &str,
        email: &str,
        failed: &mut bool,
        cached: bool,
    ) -> String {
        let enc = self.backup_enc_path(account_num, email);
        // `metadata`, not `exists`: an unsearchable directory is a read
        // failure, not an absent backup.
        let present = match std::fs::metadata(&enc) {
            Ok(_) => true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => {
                *failed = true;
                log::warn!("Failed to read credentials file: {e}");
                false
            }
        };
        if present {
            match std::fs::read(&enc) {
                // The .enc exists but could not be read: a real failure, on
                // every platform (it is the only backend off macOS).
                Err(e) => {
                    *failed = true;
                    log::warn!("Failed to read credentials file: {e}");
                }
                Ok(raw) => match b64_decode(&raw) {
                    Some(decoded) if !decoded.is_empty() => return decoded,
                    // Empty: not a real backup; try the Keychain.
                    Some(_) => {}
                    // Corrupt content falls through to the Keychain copy; not
                    // a read failure.
                    None => log::warn!("Failed to read credentials file: invalid base64 or UTF-8"),
                },
            }
        }
        if self.is_macos() {
            match self.kc_read_backup(account_num, email, cached) {
                Ok(v) => return v,
                // Expected inside the cooldown, announced once.
                Err(Error::KeychainBackedOff(_)) => *failed = true,
                Err(e) => {
                    *failed = true;
                    log::warn!("Failed to read credentials from Keychain: {e}");
                }
            }
        }
        String::new()
    }

    /// Read a slot's backup; `""` when missing or unreadable.
    ///
    /// macOS is `.enc`-wins; only an absent, empty or corrupt `.enc` falls
    /// through to the Keychain. Elsewhere the `.enc` only. `cached` lets the
    /// Keychain half come from the display read cache.
    pub fn read_account_credentials(&self, account_num: &str, email: &str, cached: bool) -> String {
        let mut failed = false;
        self.read_account_credentials_into(account_num, email, &mut failed, cached)
    }

    /// A backup read with an unreadable-vs-absent verdict: `(value,
    /// unreadable)`.
    ///
    /// `unreadable` when the read that produced `""` failed: the `.enc` exists
    /// but could not be read, or the Keychain read itself errored. A genuinely
    /// absent backup is `("", false)`. The verdict is this read's own, not the
    /// process's Keychain state: a write fallback for the active credential
    /// says nothing about whether a backup (Keychain-only by design) could be
    /// read, and concurrent readers must keep their own answers.
    pub fn read_account_credentials_ex(
        &self,
        account_num: &str,
        email: &str,
        cached: bool,
    ) -> (String, bool) {
        let mut failed = false;
        let value = self.read_account_credentials_into(account_num, email, &mut failed, cached);
        if !value.is_empty() {
            return (value, false);
        }
        (String::new(), failed)
    }

    /// Write a slot's backup (pure I/O).
    ///
    /// macOS writes the Keychain when usable, then reconciles the `.enc`
    /// away. Otherwise the `.enc` is written atomically and, on macOS, a stale
    /// Keychain copy is deleted best-effort so a recovered Keychain cannot
    /// shadow it. The current generation is retained as `.prev` first.
    pub fn write_account_credentials(
        &self,
        account_num: &str,
        email: &str,
        credentials: &str,
    ) -> Result<()> {
        self.retain_previous_backup(account_num, email, credentials);
        if self.use_keychain() {
            match self.kc_write_backup(account_num, email, credentials) {
                Ok(()) => {
                    return self.reconcile_enc_after_keychain_write(
                        account_num,
                        email,
                        credentials,
                    );
                }
                Err(e) => log::warn!("Keychain backup write failed, falling back to file: {e}"),
            }
        }
        if let Err(e) = self.write_backup_enc(account_num, email, credentials) {
            log::warn!("Failed to write credentials file: {e}");
            return Err(e);
        }
        if self.is_macos() {
            self.delete_backup_keychain_quiet(account_num, email);
        }
        Ok(())
    }

    /// Delete a slot's backup from both backends, best-effort, including the
    /// legacy `account-None-<email>` alias and the `.prev` generations. A
    /// Keychain item left behind is unreferenced cruft a re-add overwrites.
    pub fn delete_account_credentials(&self, account_num: &str, email: &str) {
        let mut nums = vec![account_num];
        if account_num != "None" {
            nums.push("None");
        }
        for num in nums {
            if let Err(e) = remove_if_exists(&self.env, &self.backup_enc_path(num, email)) {
                log::warn!("Failed to delete credentials file: {e}");
            }
            if self.is_macos() {
                self.delete_backup_keychain_quiet(num, email);
            }
            self.delete_previous_backup(num, email);
        }
    }

    /// Clear a slot key, failing closed unless emptiness is assured.
    ///
    /// For transactional pre-commit clears (swap/move and rollback): a
    /// destination that must be empty but may still serve material is the
    /// wrong-credential state the transaction exists to prevent. The served
    /// backends are deleted with errors propagating (absence is success), the
    /// Keychain delete runs even in file mode, and a final read with the
    /// unreadable verdict must find nothing.
    pub fn delete_account_credentials_strict(&self, account_num: &str, email: &str) -> Result<()> {
        self.delete_account_credentials(account_num, email);
        let enc = self.backup_enc_path(account_num, email);
        let assured = (|| -> Result<()> {
            self.env.check_write(&enc)?;
            match std::fs::remove_file(&enc) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
            if self.is_macos() {
                self.kc_delete_backup(account_num, email)?;
            }
            Ok(())
        })();
        if let Err(e) = assured {
            return Err(Error::Credential(format!(
                "Could not clear stored credentials for slot {account_num} ({email}) — \
                 aborting before commit: {e}"
            )));
        }
        let (value, unreadable) = self.read_account_credentials_ex(account_num, email, false);
        if !value.is_empty() || unreadable {
            return Err(Error::Credential(format!(
                "Could not clear stored credentials for slot {account_num} ({email}) — \
                 aborting before commit"
            )));
        }
        Ok(())
    }

    /// Drop a slot key's retained `.prev` generation (both backends),
    /// best-effort. Also called alone when a key's history stops belonging to
    /// its account (a renumber), so recovery never resurrects a displaced
    /// generation onto the key's new owner.
    pub fn delete_previous_backup(&self, account_num: &str, email: &str) {
        if let Err(e) = remove_if_exists(&self.env, &self.prev_backup_path(account_num, email)) {
            log::warn!("Failed to delete .prev file: {e}");
        }
        if self.is_macos() {
            let user = Self::prev_backup_username(account_num, email);
            if let Err(e) = self.kc_call(|k| k.delete(SECURITY_SERVICE, &user)) {
                log::warn!("Failed to delete .prev from Keychain: {e}");
            }
        }
    }

    /// Retain the slot's current backup as `.prev` before it is replaced.
    ///
    /// When the current generation cannot be read, nothing is retained and
    /// the slot's existing `.prev` is left untouched: a checkpoint of the
    /// incoming bytes could overwrite a genuine previous generation, or, as a
    /// plaintext `.enc.prev` on a locked Keychain, outrank the real Keychain
    /// `.prev` by the `.enc`-wins rule.
    pub(super) fn retain_previous_backup(
        &self,
        account_num: &str,
        email: &str,
        new_credentials: &str,
    ) {
        let (current, unreadable) = self.read_account_credentials_ex(account_num, email, false);
        if unreadable {
            log::info!(
                "Could not retain previous credential generation for account {account_num}: \
                 the current backup exists but could not be read (not absent) — no .prev \
                 recovery copy will exist for this write"
            );
            return;
        }
        if current.is_empty() || current == new_credentials {
            return;
        }
        let result = if self.use_keychain() {
            let user = Self::prev_backup_username(account_num, email);
            self.kc_call(|k| k.set(SECURITY_SERVICE, &user, &current))
        } else {
            self.atomic_b64_write(&self.prev_backup_path(account_num, email), &current)
        };
        if let Err(e) = result {
            log::warn!(
                "Failed to retain previous credential generation for account {account_num}: {e}"
            );
        }
    }

    /// Read the retained previous generation; `""` when absent or corrupt.
    /// `.enc.prev`-wins like the main backup read.
    pub fn read_previous_backup(&self, account_num: &str, email: &str) -> String {
        let prev = self.prev_backup_path(account_num, email);
        if prev.exists() {
            match std::fs::read(&prev) {
                Ok(raw) => match b64_decode(&raw) {
                    Some(d) if !d.is_empty() => return d,
                    Some(_) => {}
                    None => log::warn!("Failed to read .prev file: invalid base64 or UTF-8"),
                },
                Err(e) => log::warn!("Failed to read .prev file: {e}"),
            }
        }
        if self.is_macos() {
            let user = Self::prev_backup_username(account_num, email);
            match self.kc_call(|k| k.get(SECURITY_SERVICE, &user)) {
                Ok(v) => return v.unwrap_or_default(),
                Err(e) => log::warn!("Failed to read .prev from Keychain: {e}"),
            }
        }
        String::new()
    }
}
