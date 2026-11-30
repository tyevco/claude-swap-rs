//! Claude Code's active credential: OAuth (Keychain item and
//! `.credentials.json`) or a managed API key (Keychain item `Claude Code` or
//! `primaryApiKey` in the global config).

use std::io;
use std::path::Path;

use serde_json::{Map, Value};

use super::services::{
    active_oauth_keychain_services, active_profile_is_default,
    active_store_is_the_default_secure_store,
};
use super::{
    ACTIVE_READ_ATTEMPTS, ACTIVE_READ_RETRY_DELAY, ActiveBackend, CLAUDE_CODE_KEYCHAIN_SERVICE,
    CLAUDE_CODE_MANAGED_KEYCHAIN_SERVICE, CredentialStore, approved_form, looks_like_api_key,
};
use crate::fsutil::{self, WriteOptions};
use crate::paths::{credentials_path, global_config_path};
use crate::{Error, Result, pyjson};

/// Outcome of reading Claude Code's active credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveCredentials {
    /// The credential (OAuth JSON or a raw managed key), `Some("")` when none
    /// exists in any backend, `None` on a plaintext-file read error.
    pub value: Option<String>,
    /// The macOS OAuth Keychain read failed (locked, denied, timeout) and
    /// nothing else covered it: "keychain unavailable", not an empty slot.
    pub keychain_unavailable: bool,
    /// The OAuth Keychain read failed, even if a fallback covered it. The
    /// bytes served may be a stale generation (on macOS Claude Code rotates
    /// Keychain-only, so the file can lag). A degraded credential may be
    /// adopted or served, but its refresh token must never be consumed:
    /// POSTing a superseded one-time token yields `invalid_grant`.
    pub degraded: bool,
}

impl ActiveCredentials {
    pub(super) fn new(value: Option<String>, keychain_unavailable: bool, degraded: bool) -> Self {
        ActiveCredentials {
            value,
            keychain_unavailable,
            degraded,
        }
    }
}

fn write_opts() -> WriteOptions {
    WriteOptions::default()
}

impl CredentialStore {
    /// End a pinned file mode once the file it points at no longer exists.
    ///
    /// The pin is a claim about `.credentials.json`: the fallback write put
    /// the credential there and a residual Keychain item might shadow it.
    /// Claude Code removes the plaintext file when it stores a rotation in the
    /// Keychain, so in a long-running process (menu bar, `cswap auto`, TUI) the
    /// pin outlives its file within hours, and from then on every active read
    /// would return "" for the life of the process. With the file gone, a
    /// surviving item is what Claude Code itself is using (it reads
    /// Keychain-first), so it is the live credential.
    ///
    /// This only re-asks the Keychain; the read that follows reports its own
    /// outcome.
    pub(super) fn lift_pin_if_oauth_file_gone(&self) {
        {
            let mut s = self.state();
            if !s.pinned_to_oauth_file {
                return;
            }
            Self::expire_cooldown(&mut s, self.now());
            if s.usable != Some(false) {
                return;
            }
            if s.disabled_until.is_some() {
                return; // a later failure re-armed the cooldown; let it run
            }
            match std::fs::metadata(credentials_path(&self.env)) {
                Ok(m) if m.len() > 0 => return,
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return, // cannot tell; the pin is the conservative answer
            }
            s.usable = None;
            s.file_mode_is_ours = false;
            s.pinned_to_oauth_file = false;
            s.residual_verdict = None;
        }
        log::info!(
            "Active credentials file is gone; reading the Keychain again \
             (file mode had been pinned by a failed Keychain write)."
        );
    }

    /// Claude Code's active credential: the value, `Some("")` when there is
    /// none, `None` on a file read error.
    pub fn read_credentials(&self) -> Option<String> {
        self.read_active_credentials().value
    }

    /// Read one OAuth Keychain item with a bounded retry.
    ///
    /// Returns `(value, failed)`. `failed` only when every attempt errored; an
    /// absent item is `(None, false)` and is not retried.
    pub(super) fn read_one_oauth_keychain(&self, service: &str) -> (Option<String>, bool) {
        let mut last_error = None;
        for attempt in 0..ACTIVE_READ_ATTEMPTS {
            match self.kc_call(|k| k.get(service, self.account())) {
                Ok(v) => return (v, false),
                Err(e) => {
                    last_error = Some(e);
                    if attempt + 1 < ACTIVE_READ_ATTEMPTS {
                        self.env.clock.sleep(ACTIVE_READ_RETRY_DELAY);
                    }
                }
            }
        }
        log::warn!(
            "Keychain read failed after {ACTIVE_READ_ATTEMPTS} attempt(s), trying file: {}",
            last_error.map(|e| e.to_string()).unwrap_or_default()
        );
        (None, true)
    }

    /// The OAuth item claude reads for this environment.
    pub(super) fn read_active_oauth_keychain(&self) -> (Option<String>, bool) {
        let service = &active_oauth_keychain_services(&self.env)[0];
        let (v, failed) = self.read_one_oauth_keychain(service);
        (v.filter(|v| !v.is_empty()), failed)
    }

    /// The fallback OAuth item, when this environment has one (an explicit
    /// `CLAUDE_CONFIG_DIR` naming the default profile).
    pub(super) fn read_fallback_oauth_keychain(&self) -> (Option<String>, bool) {
        for service in active_oauth_keychain_services(&self.env).iter().skip(1) {
            let (v, failed) = self.read_one_oauth_keychain(service);
            if let Some(v) = v.filter(|v| !v.is_empty()) {
                return (Some(v), false);
            }
            if failed {
                return (None, true);
            }
        }
        (None, false)
    }

    /// Read Claude Code's active credential, classifying the outcome.
    ///
    /// Order:
    /// 1. the OAuth Keychain item for this profile (macOS, when usable), with
    ///    a bounded retry. The item for *this* profile, not the fixed name:
    ///    Claude Code stores only the default profile's credential under
    ///    `Claude Code-credentials`, and under `CLAUDE_CONFIG_DIR` a hashed
    ///    one. Reading the fixed name from a custom profile pairs one account's
    ///    token with another's identity. Redirected rather than skipped:
    ///    claude writes rotations Keychain-only there, so the file often does
    ///    not exist at all;
    /// 2. the plaintext `.credentials.json` (every platform);
    /// 3. the managed key (Keychain `Claude Code`, then `primaryApiKey`);
    /// 4. the fallback OAuth item, only when nothing above answered.
    ///
    /// Trying OAuth fully first means a macOS OAuth login that only has a file
    /// is never misread as an API key. Non-mutating.
    pub fn read_active_credentials(&self) -> ActiveCredentials {
        self.lift_pin_if_oauth_file_gone();
        let mut keychain_failed = false;
        let keychain_asked = self.use_keychain();
        if keychain_asked {
            let (val, failed) = self.read_active_oauth_keychain();
            keychain_failed = failed;
            // This read's own verdict, which a later success on some other
            // item cannot erase.
            self.state().active_read_failed = failed;
            if let Some(v) = val {
                return ActiveCredentials::new(Some(v), false, false);
            }
        } else {
            let (residual_unverified, active_failed) = {
                let s = self.state();
                (s.residual_verdict == Some(false), s.active_read_failed)
            };
            if residual_unverified || active_failed || self.keychain_unreadable() {
                // Known unusable this process: if nothing is found below, that
                // absence is "keychain unavailable", not an empty slot.
                keychain_failed = true;
            }
        }

        // 2. The plaintext file. After a failed Keychain read it may hold a
        // stale generation; that travels as `degraded`.
        match std::fs::read_to_string(credentials_path(&self.env)) {
            Ok(text) => {
                if !text.trim().is_empty() {
                    return ActiveCredentials::new(Some(text), false, keychain_failed);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                log::error!("Failed to read credentials file: {e}");
                // Keychain denied and the file unreadable is the most
                // unreadable state there is, not "no credentials".
                return ActiveCredentials::new(None, keychain_failed, keychain_failed);
            }
        }

        // 3. Managed API key.
        let key = self.read_managed_key();
        if !key.is_empty() {
            return ActiveCredentials::new(Some(key), false, keychain_failed);
        }

        // 4. The fallback OAuth item. Claude with the variable set never reads
        // it, so a seed or key just written for this environment wins over it.
        // A failed read is not retried under a second name.
        if keychain_asked && !keychain_failed && active_oauth_keychain_services(&self.env).len() > 1
        {
            let (val, failed) = if self.use_keychain() {
                self.read_fallback_oauth_keychain()
            } else {
                // The managed-key lookup above failed; the fallback item was
                // never asked, so nothing found means unreadable, not empty.
                (None, true)
            };
            keychain_failed = failed;
            self.state().active_read_failed = failed;
            if let Some(v) = val {
                return ActiveCredentials::new(Some(v), false, false);
            }
        }
        ActiveCredentials::new(Some(String::new()), keychain_failed, keychain_failed)
    }

    /// The active managed API key, or "" when absent. Non-mutating.
    ///
    /// Keychain `Claude Code` (default profile only, when usable), then
    /// `primaryApiKey`, as Claude Code's `getApiKeyFromConfigOrMacOSKeychain`.
    /// The Keychain half is gated rather than redirected: claude's managed-key
    /// service name under a custom profile has no codified derivation, and the
    /// unsuffixed item belongs to the default profile. `primaryApiKey` is read
    /// from the active profile's own config, so a custom profile's key is found.
    pub fn read_managed_key(&self) -> String {
        if active_profile_is_default(&self.env) && self.use_keychain() {
            match self.kc_call(|k| k.get(CLAUDE_CODE_MANAGED_KEYCHAIN_SERVICE, self.account())) {
                Ok(Some(v)) if !v.is_empty() => return v,
                Ok(_) => {}
                Err(e) => log::warn!("Managed-key Keychain read failed: {e}"),
            }
        }
        if let Some(cfg) = self.read_global_config()
            && let Some(Value::String(key)) = cfg.get("primaryApiKey")
            && !key.is_empty()
        {
            return key.clone();
        }
        String::new()
    }

    /// The global config as an object, `None` when absent, unreadable or not
    /// an object.
    pub(super) fn read_global_config(&self) -> Option<Map<String, Value>> {
        let path = global_config_path(&self.env);
        if !path.exists() {
            return None;
        }
        let parsed = std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|t| serde_json::from_str::<Value>(&t).map_err(|e| e.to_string()));
        match parsed {
            Ok(Value::Object(m)) => Some(m),
            Ok(_) => None,
            Err(e) => {
                log::warn!("Failed to read global config: {e}");
                None
            }
        }
    }

    /// Apply `mutate` to the global config and write it back atomically,
    /// keeping every key it does not touch. An unreadable config is refused
    /// rather than replaced by `{}`: a torn file would lose `oauthAccount`,
    /// `projects` and `mcpServers`. An absent one starts empty.
    pub(super) fn update_global_config(
        &self,
        mutate: impl FnOnce(&mut Map<String, Value>),
    ) -> Result<()> {
        let path = global_config_path(&self.env);
        let data = self.read_global_config();
        if data.is_none() && path.exists() {
            return Err(Error::CredentialWrite(format!(
                "{} exists but could not be read — refusing to overwrite it. Move or \
                 repair the file, then retry.",
                path.display()
            )));
        }
        let mut data = data.unwrap_or_default();
        mutate(&mut data);
        if let Some(parent) = path.parent() {
            self.env.check_write(parent)?;
            std::fs::create_dir_all(parent)?;
        }
        fsutil::atomic_write_text(
            &self.env,
            &path,
            &pyjson::dumps_indent2(&Value::Object(data)),
            write_opts(),
        )
    }

    /// Atomically write Claude Code's plaintext credentials file.
    pub(super) fn write_active_credentials_file(&self, credentials: &str) -> Result<()> {
        let path = credentials_path(&self.env);
        if let Some(parent) = path.parent() {
            self.env.check_write(parent)?;
            std::fs::create_dir_all(parent)?;
        }
        fsutil::atomic_write_text(&self.env, &path, credentials, write_opts())
    }

    /// Best-effort removal of this environment's active OAuth Keychain item
    /// (macOS only).
    ///
    /// Claude Code reads the Keychain before the file, so after a file write
    /// a stale item would be resurrected (Claude Code #30337). Only the first
    /// service resolved is deleted: the one claude reads here. A fallback name
    /// belongs to a claude started without the variable.
    ///
    /// Returns whether no active item can shadow the file: the delete returns
    /// only when the item is gone or was absent. True off macOS.
    pub fn delete_active_keychain_entry(&self) -> bool {
        if !self.is_macos() {
            return true;
        }
        let service = &active_oauth_keychain_services(&self.env)[0];
        self.env.keychain.delete(service, self.account()).is_ok()
    }

    /// Write Claude Code's active credential, enforcing a single auth axis.
    ///
    /// Mirrors Claude Code's `saveApiKey`/`removeApiKey`: activating one axis
    /// clears the other so a stale credential cannot shadow the switch.
    /// OAuth: write it, then clear any managed key (`approved` kept). API key:
    /// record its approval, store it, then clear the OAuth credential.
    pub fn write_credentials(&self, credentials: &str) -> Result<()> {
        if looks_like_api_key(Some(credentials)) {
            self.write_managed_credentials(credentials.trim())
        } else {
            self.write_oauth_credentials(credentials)?;
            self.clear_managed_key();
            Ok(())
        }
    }

    /// Activate a managed API key, then clear OAuth.
    ///
    /// Always records `key[-20:]` in `customApiKeyResponses.approved` (Claude
    /// Code does so on every platform, or it re-prompts). Stores the key in the
    /// Keychain when usable, else as `primaryApiKey`, as `saveApiKey` does.
    pub fn write_managed_credentials(&self, api_key: &str) -> Result<()> {
        let mut wrote_to_keychain = false;
        if self.use_keychain() {
            match self.kc_call(|k| {
                k.set(
                    CLAUDE_CODE_MANAGED_KEYCHAIN_SERVICE,
                    self.account(),
                    api_key,
                )
            }) {
                Ok(()) => wrote_to_keychain = true,
                Err(e) => {
                    log::warn!("Managed-key Keychain write failed, falling back to config: {e}")
                }
            }
        }

        let approved = Value::String(approved_form(api_key));
        let result = self.update_global_config(|cfg| {
            let mut responses = match cfg.get("customApiKeyResponses") {
                Some(Value::Object(m)) => m.clone(),
                _ => Map::new(),
            };
            let mut list = match responses.get("approved") {
                Some(Value::Array(a)) => a.clone(),
                _ => Vec::new(),
            };
            if !list.contains(&approved) {
                list.push(approved);
            }
            responses.insert("approved".into(), Value::Array(list));
            responses
                .entry("rejected")
                .or_insert_with(|| Value::Array(Vec::new()));
            cfg.insert("customApiKeyResponses".into(), Value::Object(responses));
            if wrote_to_keychain {
                // The Keychain holds the key; keep it out of plaintext config.
                cfg.shift_remove("primaryApiKey");
            } else {
                cfg.insert("primaryApiKey".into(), Value::String(api_key.to_owned()));
            }
        });
        match result {
            Ok(()) => {}
            Err(e @ Error::CredentialWrite(_)) => return Err(e),
            Err(e) => {
                return Err(Error::CredentialWrite(format!(
                    "Failed to write managed API key: {e}"
                )));
            }
        }

        self.clear_oauth_credential();
        if self.is_macos() && !wrote_to_keychain {
            // A stale `Claude Code` item may remain, and managed-key reads
            // check the Keychain first: pin so a re-probe cannot read it over
            // the fresh `primaryApiKey`. Unverified: nothing deleted that item.
            Self::pin_locked(&mut self.state(), false);
        }
        self.state().last_active_backend = Some(if wrote_to_keychain {
            ActiveBackend::Keychain
        } else {
            ActiveBackend::File
        });
        Ok(())
    }

    /// Clear any active managed API key (`removeApiKey` semantics): delete the
    /// Keychain `Claude Code` item (best-effort) and drop `primaryApiKey`.
    /// `approved` is left alone. No rewrite when no key is present. Never
    /// fails, but an unreadable config is logged distinctly: a stale
    /// `primaryApiKey` beside a fresh OAuth login bills per token.
    pub fn clear_managed_key(&self) {
        if self.is_macos() {
            let _ = self
                .env
                .keychain
                .delete(CLAUDE_CODE_MANAGED_KEYCHAIN_SERVICE, self.account());
        }
        let cfg = self.read_global_config();
        if cfg.is_none() && global_config_path(&self.env).exists() {
            log::warn!(
                "Could not clear primaryApiKey: the global config exists but could not be \
                 read (unreadable, not absent) — leaving it in place rather than \
                 overwriting it unread"
            );
            return;
        }
        if cfg.is_some_and(|c| c.get("primaryApiKey").is_some_and(|v| !v.is_null()))
            && let Err(e) = self.update_global_config(|c| {
                c.shift_remove("primaryApiKey");
            })
        {
            log::warn!("Failed to clear primaryApiKey: {e}");
        }
    }

    /// Clear the active OAuth credential, Keychain item and file. Best-effort.
    ///
    /// We remove the file here, so its absence says nothing about Claude Code
    /// having moved the credential to the Keychain: disarm the pin lift first.
    pub fn clear_oauth_credential(&self) {
        self.state().pinned_to_oauth_file = false;
        self.delete_active_keychain_entry();
        let path = credentials_path(&self.env);
        if path.exists()
            && let Err(e) = self
                .env
                .check_write(&path)
                .and_then(|()| std::fs::remove_file(&path).map_err(Error::from))
        {
            log::warn!("Failed to remove credentials file: {e}");
        }
    }

    /// Write Claude Code's active OAuth credential.
    ///
    /// macOS, default secure store, Keychain usable: write the Keychain item,
    /// then rewrite an already-present `.credentials.json` with the same
    /// credential (never create or delete one), so its mtime changes and a
    /// running Claude Code session hot-reloads the new account instead of
    /// serving its memoized token (#86). Keychain-only users keep no file.
    ///
    /// Otherwise write the file and best-effort delete this environment's
    /// Keychain item so Claude Code's Keychain-first read cannot shadow it.
    /// A custom profile takes the file route by choice: its hashed item is
    /// one cswap does not author (#206), so the switch retires it and seeds
    /// the file, and claude migrates it on its first write. That route pins
    /// file mode only when the delete could not be verified: claude (2.1.322)
    /// puts its first rotation back in the Keychain, so the next read must ask
    /// the Keychain first. Any other macOS file write pins.
    pub fn write_oauth_credentials(&self, credentials: &str) -> Result<()> {
        let keychain_usable = self.use_keychain();
        let default_store = keychain_usable && active_store_is_the_default_secure_store(&self.env);
        let deliberate_file_route = keychain_usable && !default_store;
        if default_store {
            match self.kc_call(|k| k.set(CLAUDE_CODE_KEYCHAIN_SERVICE, self.account(), credentials))
            {
                Ok(()) => {
                    self.refresh_stale_credentials_file(credentials);
                    self.state().last_active_backend = Some(ActiveBackend::Keychain);
                    return Ok(());
                }
                Err(e) => log::warn!("Keychain write failed, falling back to file: {e}"),
            }
        }

        self.write_active_credentials_file(credentials)
            .map_err(|e| Error::CredentialWrite(format!("Failed to write credentials: {e}")))?;
        let cleared = self.delete_active_keychain_entry();
        let mut s = self.state();
        if self.is_macos() && !(deliberate_file_route && cleared) {
            Self::pin_locked(&mut s, cleared);
            s.pinned_to_oauth_file = true;
        }
        s.last_active_backend = Some(ActiveBackend::File);
        Ok(())
    }

    /// Rewrite an already-present `.credentials.json` after a Keychain write so
    /// its mtime changes. Claude Code invalidates its memoized OAuth token only
    /// when this file's mtime changes or it is absent. Best-effort: the
    /// Keychain write already succeeded.
    pub(super) fn refresh_stale_credentials_file(&self, credentials: &str) {
        if !Path::exists(&credentials_path(&self.env)) {
            return;
        }
        if let Err(e) = self.write_active_credentials_file(credentials) {
            log::warn!(
                "Could not refresh .credentials.json after Keychain write ({e}); a running \
                 session may not hot-reload until restart"
            );
        }
    }
}
