//! Session-profile lifecycle as the switcher drives it: where a slot's
//! profile is, whether something runs against it, invalidating, adopting and
//! deleting it. The profile helpers themselves are in [`crate::session`].

use std::path::PathBuf;

use serde_json::Value;

use super::Switcher;
use super::format::label_token_status;
use super::usage::AccountInfoRow;
use crate::credentials::looks_like_api_key;
use crate::session::{
    clear_session_stale, delete_macos_keychain_entry, is_session_stale, profile_is_quiescent,
    read_session_credentials, read_session_identity, scan_live_sessions, session_dir_for,
    session_identity_drifted,
};
use crate::{Error, Result, oauth};

/// Python's `float(x or 0)` for a credential's `expiresAt`; `None` where
/// `float()` would raise.
fn expires_at_of(v: Option<&Value>) -> Option<f64> {
    match v {
        None | Some(Value::Null) => Some(0.0),
        Some(Value::Bool(b)) => Some(f64::from(u8::from(*b))),
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) if s.is_empty() => Some(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(Value::Array(a)) if a.is_empty() => Some(0.0),
        Some(Value::Object(o)) if o.is_empty() => Some(0.0),
        Some(_) => None,
    }
}

impl Switcher {
    /// A slot's session profile directory.
    pub fn session_dir(&self, account_num: &str, email: &str) -> PathBuf {
        session_dir_for(&self.backup_dir, account_num, email)
    }

    /// PIDs of Claude Code instances running against a slot's profile.
    ///
    /// Scan-shaped: an unreadable record contributes no PID. Fine for the
    /// usage heuristics; a destructive guard uses
    /// [`Switcher::ensure_no_live_session`], which also counts unreadable
    /// records.
    pub fn live_session_pids(&self, account_num: &str, email: &str) -> Vec<i64> {
        scan_live_sessions(&self.env, &self.session_dir(account_num, email))
            .0
            .into_iter()
            .map(|s| s.pid)
            .collect()
    }

    /// Source-labelled token-status lines for one account's display row.
    ///
    /// The active slot reports its live credential. An inactive slot reports
    /// its session profile (when one exists and is still this account's)
    /// before its stored backup, since after a session ran the profile holds
    /// the newer generation. A managed API key has no token status. Read-only.
    pub fn token_status_lines(&self, row: &AccountInfoRow) -> Vec<String> {
        let now = self.env.clock.now();
        if looks_like_api_key(Some(&row.credentials)) {
            return Vec::new();
        }
        if row.is_active {
            return label_token_status("active profile", &row.credentials, now)
                .into_iter()
                .collect();
        }
        let mut lines = Vec::new();
        let session_dir = self.session_dir(&row.number.to_string(), &row.email);
        if let Some(session_creds) =
            read_session_credentials(&self.env, &session_dir).filter(|c| !c.is_empty())
        {
            if session_identity_drifted(&session_dir, &row.email, &row.org_uuid) {
                lines.push("session profile: ignored (different account)".to_owned());
            } else if let Some(line) = label_token_status("session profile", &session_creds, now) {
                lines.push(line);
            }
        }
        lines.extend(label_token_status("stored backup", &row.credentials, now));
        lines
    }

    /// Public form of [`Switcher::live_session_pids`].
    pub fn live_session_pids_for(&self, account_num: &str, email: &str) -> Vec<i64> {
        self.live_session_pids(account_num, email)
    }

    /// Refuse a destructive operation while a session-mode Claude Code is
    /// live against the slot, or while its records cannot be read: an
    /// unreadable record is not evidence that nothing runs.
    pub fn ensure_no_live_session(
        &self,
        account_num: &str,
        email: &str,
        action: &str,
    ) -> Result<()> {
        let pids = self.live_session_pids(account_num, email);
        if !pids.is_empty() {
            let list: Vec<String> = pids.iter().map(i64::to_string).collect();
            return Err(Error::Session(format!(
                "Account-{account_num} ({email}) has a live session-mode Claude instance \
                 (PID {}). Exit it first, then retry {action}.",
                list.join(", ")
            )));
        }
        let session_dir = self.session_dir(account_num, email);
        let (_, unreadable) = scan_live_sessions(&self.env, &session_dir);
        if unreadable > 0 {
            return Err(Error::Session(format!(
                "Account-{account_num} ({email}) has {unreadable} session record(s) that \
                 could not be read, so whether a Claude instance is live cannot be \
                 determined. Inspect {} and remove or repair them, then retry {action}.",
                session_dir.join("sessions").display()
            )));
        }
        Ok(())
    }

    /// Drop a profile's credential material, keeping its history. The next
    /// `cswap run` fails the reuse check and re-bootstraps from the backup.
    pub fn invalidate_session_credentials(&self, account_num: &str, email: &str) -> Result<()> {
        let session_dir = self.session_dir(account_num, email);
        if !session_dir.exists() {
            return Ok(());
        }
        delete_macos_keychain_entry(&self.env, &session_dir);
        let creds = session_dir.join(".credentials.json");
        self.env.check_write(&creds)?;
        match std::fs::remove_file(&creds) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        clear_session_stale(&self.env, &session_dir);
        log::info!("Invalidated session credentials for account {account_num}");
        Ok(())
    }

    /// The profile's credential when it is a newer generation of this slot's
    /// token family than the stored backup, else `None`.
    ///
    /// Claude Code rotates the family inside a profile and the backup never
    /// follows, so after a session that refreshed, the backup holds a
    /// consumed generation. Generations are told apart by fingerprint and
    /// ordered by access-token expiry (every refresh and login issues a token
    /// expiring later), which also keeps a fresh re-login in the backup from
    /// reading as drift. `None` outright for a profile an in-session `/login`
    /// re-pointed at another account, one flagged stale, and anything
    /// unreadable (a read error is not evidence of drift).
    pub fn session_profile_ahead(
        &self,
        account_num: &str,
        email: &str,
        org_uuid: &str,
    ) -> Option<String> {
        let session_dir = self.session_dir(account_num, email);
        if is_session_stale(&session_dir) {
            return None;
        }
        let profile =
            read_session_credentials(&self.env, &session_dir).filter(|p| !p.is_empty())?;
        if session_identity_drifted(&session_dir, email, org_uuid) {
            return None;
        }
        let (backup, unreadable) = self.read_account_credentials_ex(account_num, email, false);
        if unreadable {
            return None;
        }
        if oauth::credential_fingerprint(&profile) == oauth::credential_fingerprint(&backup) {
            return None;
        }
        let issued = oauth::extract_oauth_data(&profile).unwrap_or_default();
        let stored = oauth::extract_oauth_data(&backup).unwrap_or_default();
        let newer =
            expires_at_of(issued.get("expiresAt"))? > expires_at_of(stored.get("expiresAt"))?;
        newer.then_some(profile)
    }

    /// Capture a quiescent profile's credential into the slot backup, under
    /// the account lock. See [`Switcher::adopt_session_credential_locked`].
    pub fn adopt_session_credential(
        &self,
        account_num: &str,
        email: &str,
        org_uuid: &str,
    ) -> Result<Option<bool>> {
        let _lock = self.account_lock()?;
        self.adopt_session_credential_locked(account_num, email, org_uuid)
    }

    /// The body of [`Switcher::adopt_session_credential`]; the caller holds
    /// the account lock (swap and move hold it across their whole span).
    ///
    /// The complement of [`Switcher::post_backup_write`]: that direction
    /// invalidates a profile when the backup moves, this one advances the
    /// backup when the profile did. The store write is the pure one, since
    /// the post-write hook would invalidate the very profile just captured.
    ///
    /// - `Some(true)`: the backup was advanced.
    /// - `Some(false)`: the profile is not ahead (same generation, behind a
    ///   re-login, stale-marked, gone, or another account's).
    /// - `None`: undecidable, nothing written: something runs against the
    ///   profile, a record is unreadable, or the profile's identity cannot be
    ///   read (this is a WRITE, and a profile re-pointed at another account
    ///   whose identity file then broke would land a foreign credential).
    ///   Checked after the generation test, so a profile provably on the
    ///   backup's generation still answers `Some(false)`.
    pub fn adopt_session_credential_locked(
        &self,
        account_num: &str,
        email: &str,
        org_uuid: &str,
    ) -> Result<Option<bool>> {
        let session_dir = self.session_dir(account_num, email);
        if !profile_is_quiescent(&self.env, &session_dir) {
            return Ok(None);
        }
        let Some(profile) = self.session_profile_ahead(account_num, email, org_uuid) else {
            return Ok(Some(false));
        };
        if read_session_identity(&session_dir).is_none() {
            return Ok(None);
        }
        self.store
            .write_account_credentials(account_num, email, &profile)?;
        log::info!("Adopted account {account_num}'s session profile credential into its backup");
        Ok(Some(true))
    }

    /// Advance a slot's backup to its profile's generation before swap or
    /// move relocates the backup. The caller holds the account lock and has
    /// passed [`Switcher::ensure_no_live_session`].
    ///
    /// The profile's hashed Keychain item cannot follow a relocation (its
    /// service name hashes the old path) and is deleted with the old key, so
    /// relocating an un-adopted backup seeds the destination from a consumed
    /// grant and loses the fresh one. Refuses only when adoption is
    /// undecidable while the profile is provably ahead.
    pub fn adopt_before_relocation(
        &self,
        account_num: &str,
        email: &str,
        org_uuid: &str,
        action: &str,
    ) -> Result<()> {
        let adopted = self.adopt_session_credential_locked(account_num, email, org_uuid)?;
        if adopted.is_none()
            && self
                .session_profile_ahead(account_num, email, org_uuid)
                .is_some()
        {
            return Err(Error::Session(format!(
                "Account-{account_num} ({email}) has a session profile whose credential has \
                 rotated past the stored backup, and it could not be adopted into the \
                 backup: the profile's identity file (.claude.json) could not be read, or a \
                 Claude instance started against it just now. Relocating the backup would \
                 carry a consumed generation and lose the fresh one. Re-login inside the \
                 profile ('cswap run {account_num}', then /login) so its identity is \
                 rewritten, then retry {action}."
            )));
        }
        Ok(())
    }

    /// Remove a slot's session profile dir and its Keychain item.
    ///
    /// The Keychain item first and unconditionally: its service name hashes
    /// the dir PATH, which is known whether or not the dir still exists, and
    /// swap and move relocate the dir before pruning the old key, so the dir
    /// being gone is the normal case here. The stale marker is a sibling of
    /// the dir and outlives it, so it is cleared explicitly, or the next
    /// profile in this slot would re-bootstrap on a flag nothing set for it.
    /// A dir or marker that survives is logged, not raised: the caller has
    /// already deleted the credentials and must reach the roster write.
    pub fn delete_session_profile(&self, account_num: &str, email: &str) -> Result<()> {
        let session_dir = self.session_dir(account_num, email);
        delete_macos_keychain_entry(&self.env, &session_dir);
        if session_dir.exists() {
            self.env.check_write(&session_dir)?;
            let _ = std::fs::remove_dir_all(&session_dir);
        }
        let cleared = clear_session_stale(&self.env, &session_dir);
        if session_dir.exists() || !cleared {
            log::warn!(
                "Could not fully remove account {account_num}'s session profile at {}; \
                 credentials are gone but the profile dir and/or its stale marker survive \
                 (check permissions on it and its parent).",
                session_dir.display()
            );
            return Ok(());
        }
        log::info!(
            "Removed session profile for account {account_num} at {}",
            session_dir.display()
        );
        Ok(())
    }
}
