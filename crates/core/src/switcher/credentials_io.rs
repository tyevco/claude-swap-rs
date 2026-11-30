//! The switcher's side of credential storage: thin calls into
//! [`CredentialStore`], plus what only the switcher knows (session profiles to
//! invalidate after a backup write, which profile a capture reads).
//!
//! Python proxies the store's Keychain capability state
//! (`_keychain_usable_cache`, `_keychain_disabled_until`,
//! `_last_active_credentials_backend`) and its private helpers (`_kc_call`,
//! `_kc_read_backup`, `_kc_write_backup`, `_write_backup_enc`,
//! `_delete_backup_keychain_quiet`) through the switcher for its test suite.
//! The Rust store keeps that state private; callers use the store's public
//! methods through [`Switcher::store`].
//!
//! [`CredentialStore`]: crate::credentials::CredentialStore

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::format::same_directory;
use super::{Fault, Switcher};
use crate::credentials::{
    ActiveCredentials, CLAUDE_CODE_KEYCHAIN_SERVICE, merge_shared_credential_fields,
    shared_credential_fields,
};
use crate::fsutil::{WriteOptions, atomic_write_text};
use crate::mappings::MappingStore;
use crate::paths::{default_claude_config_home, global_config_path};
use crate::session::{mark_session_stale, read_config_dir_credentials};
use crate::{Error, Result};

impl Switcher {
    /// Whether credential ops target the macOS Keychain right now.
    pub fn use_keychain(&self) -> bool {
        self.store.use_keychain()
    }

    /// The active credential; `None` when there is none or it is unreadable.
    pub fn read_credentials(&self) -> Option<String> {
        self.store.read_credentials()
    }

    /// The active credential with its read verdict.
    pub fn read_active_credentials(&self) -> ActiveCredentials {
        #[cfg(test)]
        if let Some(active) = self.hooks.active() {
            return active;
        }
        self.store.read_active_credentials()
    }

    /// Write the active credential.
    pub fn write_credentials(&self, credentials: &str) -> Result<()> {
        self.fault(Fault::WriteCredentials)?;
        self.store.write_credentials(credentials)
    }

    /// Whether per-slot backups go to `.enc` files rather than the Keychain.
    pub fn uses_file_backup_backend(&self) -> bool {
        self.store.uses_file_backup_backend()
    }

    /// A slot's `.enc` backup path.
    pub fn backup_enc_path(&self, account_num: &str, email: &str) -> PathBuf {
        self.store.backup_enc_path(account_num, email)
    }

    /// Refuse to CAPTURE bytes a degraded read produced; the value this read
    /// produced otherwise.
    ///
    /// A degraded read is the plaintext fallback after the macOS Keychain
    /// could not be read, which may be a superseded generation (Claude Code
    /// rotates Keychain-only): capturing it would file a spent refresh token
    /// against the slot. The value is returned so the caller captures these
    /// exact bytes: a second read could answer differently and slip past.
    pub fn refuse_degraded_capture(&self) -> Result<Option<String>> {
        let active = self.read_active_credentials();
        if active.degraded {
            return Err(Error::CredentialRead(
                "The macOS Keychain is unreadable right now (locked or no GUI session), so \
                 the only readable credential is a plaintext fallback that may be a \
                 superseded generation — capturing it would file a spent refresh token \
                 against this slot. Retry from a GUI terminal."
                    .into(),
            ));
        }
        Ok(active.value)
    }

    /// Read the credential of the profile the environment points at, the
    /// way Claude Code resolves it, so a slot's email and token come from one
    /// profile.
    ///
    /// Claude Code (2.1.220 `getMacOsKeychainStorageServiceName` and the
    /// storage-path resolution) takes secure storage from
    /// `CLAUDE_SECURESTORAGE_CONFIG_DIR` when it is *defined*, else
    /// `CLAUDE_CONFIG_DIR`; defined-but-empty means the default secure store
    /// (the unsuffixed Keychain item, `~/.claude/.credentials.json`). The
    /// active store's Keychain backend is pinned to the unsuffixed item, so
    /// on macOS it would pair one account's email with another's token.
    ///
    /// Two fallbacks stay inside that profile: an env var naming the default
    /// profile means the active store, and a managed API key is the profile's
    /// own `primaryApiKey`. Strict on the Keychain: an unreadable (not
    /// absent) item is [`Error::CredentialRead`]. Read-only.
    pub fn read_capture_credentials(&self) -> Result<Option<String>> {
        let secure_env = self
            .env
            .var("CLAUDE_SECURESTORAGE_CONFIG_DIR")
            .map(|v| v.to_string_lossy().into_owned());
        let config_dir = self
            .env
            .var_nonempty("CLAUDE_CONFIG_DIR")
            .map(|v| v.to_string_lossy().into_owned());

        if let Some(secure) = secure_env {
            // A defined override names the only store Claude Code reads for
            // this environment. On a miss it sees a logged-out environment,
            // so there is no fallback into the active store (whose file
            // backend follows CLAUDE_CONFIG_DIR: a cross-profile capture).
            let (dir, service) = if secure.is_empty() {
                (
                    default_claude_config_home(&self.env)
                        .to_string_lossy()
                        .into_owned(),
                    Some(CLAUDE_CODE_KEYCHAIN_SERVICE),
                )
            } else {
                (secure, None)
            };
            let creds = read_config_dir_credentials(&self.env, &dir, true, service)?;
            return Ok(Some(creds.filter(|c| !c.is_empty()).unwrap_or_default()));
        }
        let Some(config_dir) = config_dir else {
            return self.refuse_degraded_capture();
        };
        if let Some(creds) = read_config_dir_credentials(&self.env, &config_dir, true, None)?
            .filter(|c| !c.is_empty())
        {
            return Ok(Some(creds));
        }
        if same_directory(
            Path::new(&config_dir),
            &default_claude_config_home(&self.env),
        ) {
            // Safe only here: the active store's env-following file backend
            // and the default profile coincide.
            return self.refuse_degraded_capture();
        }
        // Only this profile's own primaryApiKey, never the unsuffixed
        // "Claude Code" Keychain item, which belongs to the default profile.
        let key = self
            .read_json(&global_config_path(&self.env))
            .and_then(|c| c.get("primaryApiKey").cloned());
        Ok(Some(match key {
            Some(Value::String(k)) => k,
            _ => String::new(),
        }))
    }

    /// Compose the credential to activate from its two owners.
    ///
    /// The machine-shared OAuth integrations (`SHARED_CREDENTIAL_KEYS`,
    /// notably `mcpOAuth`) are frozen in the slot at backup time and may hold
    /// rotated-out refresh tokens, while the live credential's copies are the
    /// current generation: for those keys the live credential wins, absence
    /// included. Every other field travels with the slot. With no live JSON
    /// credential to take shared fields from, the stored blob activates
    /// unchanged.
    pub fn prepare_credentials_for_activation(
        &self,
        target_credentials: &str,
        live_credentials: Option<&str>,
    ) -> String {
        match shared_credential_fields(live_credentials) {
            None => target_credentials.to_owned(),
            Some(live_shared) => merge_shared_credential_fields(target_credentials, &live_shared),
        }
    }

    /// Invalidate a slot's session profile after its backup changed.
    ///
    /// A profile seeded from the old credential may hold a stale or
    /// rotated-out token that still passes the local reuse check, so its
    /// credential material is dropped and the next `cswap run` re-bootstraps
    /// from the fresh backup (history is kept). A LIVE session keeps its copy
    /// (Claude Code manages it) but gets a stale marker, so the bootstrap runs
    /// once it is no longer live.
    pub fn post_backup_write(&self, account_num: &str, email: &str) -> Result<()> {
        self.fault(Fault::PostBackupWrite { account_num })?;
        if !self.live_session_pids(account_num, email).is_empty() {
            if !mark_session_stale(&self.env, &self.session_dir(account_num, email)) {
                log::error!(
                    "Account {account_num}'s backup credentials changed but its live session \
                     profile could not be marked stale; it may keep serving the superseded \
                     generation once it exits."
                );
            }
            Ok(())
        } else {
            self.invalidate_session_credentials(account_num, email)
        }
    }

    /// A slot's backup; `""` when missing or unreadable. `cached` lets a
    /// display read be served from the store's read cache.
    pub fn read_account_credentials_with(
        &self,
        account_num: &str,
        email: &str,
        cached: bool,
    ) -> String {
        self.store
            .read_account_credentials(account_num, email, cached)
    }

    /// A slot's backup, read fresh; `""` when missing or unreadable.
    pub fn read_account_credentials(&self, account_num: &str, email: &str) -> String {
        self.read_account_credentials_with(account_num, email, false)
    }

    /// A slot's backup with its read verdict: `(value, unreadable)`.
    pub fn read_account_credentials_ex(
        &self,
        account_num: &str,
        email: &str,
        cached: bool,
    ) -> (String, bool) {
        if self
            .fault(Fault::ReadAccountCredentialsEx { account_num })
            .is_err()
        {
            return (String::new(), true);
        }
        self.store
            .read_account_credentials_ex(account_num, email, cached)
    }

    /// Write a slot's backup, then invalidate its session profile.
    ///
    /// Takes NO lock: a caller that needs one holds the account lock already
    /// (it is not reentrant).
    ///
    /// PAST THE STORE WRITE, NOTHING MAY FAIL. The write advances the slot,
    /// and every caller reads an error here as "the persist failed": after a
    /// refresh POST that would stash a successor identical to what the store
    /// now holds and demote a successful refresh. So a failed invalidation
    /// (EACCES on the session dir, a read-only mount: I/O errors) leaves the
    /// stale marker instead, which forces the re-bootstrap regardless, and is
    /// logged. Only I/O errors are contained: the sandbox guard must still
    /// surface a write that escaped it.
    pub fn write_account_credentials(
        &self,
        account_num: &str,
        email: &str,
        credentials: &str,
    ) -> Result<()> {
        self.fault(Fault::WriteAccountCredentials { account_num, email })?;
        self.store
            .write_account_credentials(account_num, email, credentials)?;
        match self.post_backup_write(account_num, email) {
            Ok(()) => Ok(()),
            Err(Error::Io(e)) => {
                if mark_session_stale(&self.env, &self.session_dir(account_num, email)) {
                    log::warn!(
                        "Stored account {account_num}'s credential but could not invalidate \
                         its session profile; marked it stale so the next run \
                         re-bootstraps. ({e})"
                    );
                } else {
                    log::error!(
                        "Stored account {account_num}'s credential but could NOT invalidate \
                         its session profile OR mark it stale; the profile may keep serving \
                         the superseded generation until its token expires. ({e})"
                    );
                }
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Delete a slot's backup from every backend, best-effort.
    pub fn delete_account_credentials(&self, account_num: &str, email: &str) {
        self.store.delete_account_credentials(account_num, email);
    }

    /// Pre-commit clear that fails unless the key provably reads empty.
    pub fn delete_account_credentials_strict(&self, account_num: &str, email: &str) -> Result<()> {
        self.fault(Fault::DeleteAccountCredentialsStrict { account_num, email })?;
        self.store
            .delete_account_credentials_strict(account_num, email)
    }

    /// Delete every backup file of a slot (credential and config) and its
    /// session profile.
    ///
    /// The single chokepoint for every path that removes or displaces a
    /// slot: refuses ([`Error::Session`]) while a session-mode Claude Code is
    /// live against it, so a stale profile never outlives its account.
    pub fn delete_account_files(&self, account_num: &str, email: &str) -> Result<()> {
        self.ensure_no_live_session(account_num, email, "the operation")?;
        self.delete_account_credentials(account_num, email);
        let config_file = self.config_backup_path(account_num, email);
        if config_file.exists() {
            self.env.check_write(&config_file)?;
            std::fs::remove_file(&config_file)?;
        }
        self.delete_session_profile(account_num, email)?;
        Ok(())
    }

    /// Drop directory mappings for an identity that no longer has a slot.
    ///
    /// For an identity leaving the roster for good (remove, a `--slot`
    /// overwrite). Slot migration and `--import --force` keep the
    /// (email, org) identity mappings are keyed by, so they need no pruning.
    pub fn prune_mappings(&self, email: &str, org_uuid: &str) -> Result<()> {
        let pruned =
            MappingStore::new(self.env.clone(), &self.backup_dir).prune_account(email, org_uuid)?;
        if pruned > 0 {
            self.console.line(&self.console.printer.dimmed(&format!(
                "Removed {pruned} directory mapping(s) for this account"
            )));
        }
        Ok(())
    }

    /// `configs/.claude-config-<num>-<email>.json`.
    pub fn config_backup_path(&self, account_num: &str, email: &str) -> PathBuf {
        self.store.layout().config_backup_path(account_num, email)
    }

    /// A slot's config backup; `""` when absent.
    pub fn read_account_config(&self, account_num: &str, email: &str) -> Result<String> {
        let path = self.config_backup_path(account_num, email);
        if !path.exists() {
            return Ok(String::new());
        }
        Ok(std::fs::read_to_string(path)?)
    }

    /// Write a slot's config backup, atomically: a torn backup config is a
    /// broken future restore.
    pub fn write_account_config(&self, account_num: &str, email: &str, config: &str) -> Result<()> {
        atomic_write_text(
            &self.env,
            &self.config_backup_path(account_num, email),
            config,
            WriteOptions::default(),
        )
    }

    /// Whether a slot has both a stored credential and a config backup.
    ///
    /// Eligibility only (rotation candidates, a snapshot's `switchable`): the
    /// credential read is served from the display cache, and every activation
    /// re-reads the backup fresh. Tolerates sequence entries whose record was
    /// removed.
    pub fn account_is_switchable(&self, account_num: &str) -> Result<bool> {
        let data = self.get_sequence_data()?.unwrap_or_default();
        let Some(record) = super::roster::record_of(&data, account_num) else {
            return Ok(false);
        };
        let email = super::roster::str_field(record, "email");
        if self
            .read_account_credentials_with(account_num, email, true)
            .is_empty()
        {
            return Ok(false);
        }
        Ok(!self
            .read_account_config(account_num, email)
            .unwrap_or_default()
            .is_empty())
    }

    /// Persist rotated credentials to an INACTIVE slot's backup, under the
    /// account lock. Never routes to the active store. The caller must NOT
    /// hold the lock (it is not reentrant).
    pub fn persist_backup_credentials(
        &self,
        account_num: &str,
        email: &str,
        credentials: &str,
    ) -> Result<()> {
        let _lock = self.account_lock()?;
        self.write_account_credentials(account_num, email, credentials)
    }
}
