//! Slot renumbering: `swap` (two accounts trade numbers) and `move` (one
//! account to a number, trading with an occupant if there is one).
//!
//! Everything keyed by a slot number moves with the account: the roster
//! record (aliases and policy included), the credential and config backups,
//! membership in `sequence` (kept sorted, so rotation and `cswap list` follow
//! the new numbers), `activeAccountNumber`, and the session profile directory.
//! Directory mappings key on (email, org) and are unaffected. Usage-cache rows
//! and auto-switch quarantine entries key on the number but carry the account
//! identity, so a moved row fails its identity check and self-heals.
//!
//! The whole resolve-validate-mutate span runs under the account lock. The
//! `sequence.json` write is the commit point: a failure before it puts both
//! slots back (through durable staged copies when the backup keys overlap),
//! and after it only best-effort cleanup of stale keys remains.

use std::io::Write;
use std::path::PathBuf;

use serde_json::Value;

use super::Switcher;
use super::roster::{accounts_of, is_digits, record_of, str_field, touch};
use crate::{Error, Result, pyjson};

/// Staged pre-swap copies, `(key, path)` in creation order.
type Staging = Vec<(String, PathBuf)>;

/// Renumber `sequence` through `map`, then sort it.
fn renumber_sequence(data: &mut serde_json::Map<String, Value>, map: impl Fn(i64) -> Option<i64>) {
    let mut seq: Vec<Value> = data
        .get("sequence")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|v| match v.as_i64().and_then(&map) {
            Some(n) => Value::from(n),
            None => v,
        })
        .collect();
    seq.sort_by_key(|v| v.as_i64().unwrap_or(i64::MAX));
    data.insert("sequence".into(), Value::Array(seq));
}

impl Switcher {
    /// Exchange two accounts' slot numbers. Returns the two resolved numbers
    /// `(first_num, second_num)`.
    pub fn swap_accounts(&self, first: &str, second: &str) -> Result<(String, String)> {
        if !self.sequence_file.exists() {
            return Err(Error::Config("No accounts are managed yet".into()));
        }
        // Local I/O only from here on, so the lock can span the whole
        // resolve-validate-mutate sequence.
        self.refuse_session_shell()?;
        let _lock = self.account_lock()?;
        self.swap_accounts_locked(first, second)
    }

    /// A backup read for swap/move's pre-mutation snapshot; an unreadable
    /// (not absent) backup is [`Error::Config`]. Nothing has moved yet, so
    /// aborting here beats committing a relocation that drops the slot's live
    /// refresh token in favour of an empty destination.
    pub fn read_backup_or_abort(&self, account_num: &str, email: &str) -> Result<String> {
        let (creds, unreadable) = self.read_account_credentials_ex(account_num, email, false);
        if unreadable {
            return Err(Error::Config(format!(
                "Account-{account_num}'s stored credential could not be read (keychain \
                 unavailable?); nothing was changed. Retry once it is readable again."
            )));
        }
        Ok(creds)
    }

    /// The body of [`Switcher::swap_accounts`]; the caller holds the account
    /// lock. Split out so [`Switcher::move_account`] can resolve and dispatch
    /// inside one acquisition (the lock is not reentrant): a number resolved
    /// outside it could be renumbered by a concurrent swap or move.
    pub fn swap_accounts_locked(&self, first: &str, second: &str) -> Result<(String, String)> {
        self.get_sequence_data_migrated()?;
        let num_a = self.require_identifier(first)?;
        let num_b = self.require_identifier(second)?;
        if num_a == num_b {
            return Err(Error::Validation(
                "Cannot swap an account with itself".into(),
            ));
        }
        let mut data = self.get_sequence_data()?.unwrap_or_default();
        let record_a = record_of(&data, &num_a)
            .cloned()
            .ok_or_else(|| Error::AccountNotFound(format!("Account-{num_a} does not exist")))?;
        let record_b = record_of(&data, &num_b)
            .cloned()
            .ok_or_else(|| Error::AccountNotFound(format!("Account-{num_b} does not exist")))?;
        let email_a = str_field(&record_a, "email").to_owned();
        let email_b = str_field(&record_b, "email").to_owned();

        // Backups and session profiles are keyed by (slot, email):
        // relocating them under a live session would pull state out from
        // under a running process.
        self.ensure_no_live_session(&num_a, &email_a, "--swap-accounts")?;
        self.ensure_no_live_session(&num_b, &email_b, "--swap-accounts")?;

        // A profile that rotated past its backup advances the backup first:
        // the backup is what moves.
        let org_a = str_field(&record_a, "organizationUuid").to_owned();
        let org_b = str_field(&record_b, "organizationUuid").to_owned();
        self.adopt_before_relocation(&num_a, &email_a, &org_a, "--swap-accounts")?;
        self.adopt_before_relocation(&num_b, &email_b, &org_b, "--swap-accounts")?;

        // Read both slots up front so a read failure aborts before anything
        // moves. Missing material reads as "" and stays missing after.
        let creds_a = self.read_backup_or_abort(&num_a, &email_a)?;
        let creds_b = self.read_backup_or_abort(&num_b, &email_b)?;
        let config_a = self.read_account_config(&num_a, &email_a)?;
        let config_b = self.read_account_config(&num_b, &email_b)?;

        let mut staging: Staging = Vec::new();
        let mutation = (|| -> Result<()> {
            if email_a == email_b {
                // The two slots' backup keys fully overlap, so each write
                // below overwrites the other account's material. Park durable
                // copies first (a staging failure aborts before any change).
                staging = self.stage_overlap_material(&[
                    (&num_a, &creds_a, &config_a),
                    (&num_b, &creds_b, &config_b),
                ])?;
            }
            self.swap_session_dirs(&num_a, &email_a, &num_b, &email_b);

            // Set each destination key to its owner's exact state: write what
            // exists, actively clear what does not, so an empty source never
            // leaves the other account's (or a crash's stale) material
            // serving. Old keys are cleared only after the commit.
            if creds_a.is_empty() {
                self.delete_account_credentials_strict(&num_b, &email_a)?;
            } else {
                self.write_account_credentials(&num_b, &email_a, &creds_a)?;
            }
            if config_a.is_empty() {
                self.delete_config_backup(&num_b, &email_a)?;
            } else {
                self.write_account_config(&num_b, &email_a, &config_a)?;
            }
            if creds_b.is_empty() {
                self.delete_account_credentials_strict(&num_a, &email_b)?;
            } else {
                self.write_account_credentials(&num_a, &email_b, &creds_b)?;
            }
            if config_b.is_empty() {
                self.delete_config_backup(&num_a, &email_b)?;
            } else {
                self.write_account_config(&num_a, &email_b, &config_b)?;
            }

            if let Some(accounts) = data.get_mut("accounts").and_then(Value::as_object_mut) {
                accounts.insert(num_a.clone(), Value::Object(record_b.clone()));
                accounts.insert(num_b.clone(), Value::Object(record_a.clone()));
            }
            let (int_a, int_b) = (parse_slot(&num_a), parse_slot(&num_b));
            renumber_sequence(&mut data, |n| {
                if Some(n) == int_a {
                    int_b
                } else if Some(n) == int_b {
                    int_a
                } else {
                    Some(n)
                }
            });
            let active = data.get("activeAccountNumber").and_then(Value::as_i64);
            if active.is_some() && active == int_a {
                data.insert("activeAccountNumber".into(), opt_int(int_b));
            } else if active.is_some() && active == int_b {
                data.insert("activeAccountNumber".into(), opt_int(int_a));
            }
            touch(self, &mut data);
            // The commit point: the rename publishes the swap.
            self.write_json(&self.sequence_file, &data)
        })();
        if let Err(e) = mutation {
            self.rollback_swap(
                (&num_a, &email_a, &creds_a, &config_a),
                (&num_b, &email_b, &creds_b, &config_b),
                &staging,
            );
            return Err(e);
        }

        // Post-commit cleanup, best effort: a failure leaks a stale file,
        // never a wrong read, but a stale key under a freed number would
        // poison a future same-email account landing on it.
        if email_a != email_b {
            for (num, email) in [(&num_a, &email_a), (&num_b, &email_b)] {
                if let Err(e) = self.delete_account_files(num, email) {
                    log::error!("Stale backup left under old key {num} ({email}): {e}");
                }
            }
        }
        // The .prev generations retained while writing the destination keys
        // hold the displaced material, which recovery must never resurrect
        // onto the key's new owner.
        if !creds_a.is_empty() {
            self.store.delete_previous_backup(&num_b, &email_a);
        }
        if !creds_b.is_empty() {
            self.store.delete_previous_backup(&num_a, &email_b);
        }
        self.discard_staging(&staging);
        log::info!("Swapped slots: {num_a} ({email_a}) <-> {num_b} ({email_b})");
        Ok((num_a, num_b))
    }

    /// Delete one slot key's config backup, if present. Unconditional:
    /// missing is fine, any other failure is returned (the required-clear
    /// paths need the abort).
    pub fn delete_config_backup(&self, account_num: &str, email: &str) -> Result<()> {
        let path = self.config_backup_path(account_num, email);
        self.env.check_write(&path)?;
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Remove staged pre-swap copies. A copy that cannot be removed holds
    /// plaintext credentials and blocks the next same-email swap, so the user
    /// is told.
    pub(crate) fn discard_staging(&self, staging: &[(String, PathBuf)]) {
        for (_, path) in staging {
            let removed =
                self.env
                    .check_write(path)
                    .and_then(|()| match std::fs::remove_file(path) {
                        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                        _ => Ok(()),
                    });
            if let Err(e) = removed {
                log::error!("Could not remove swap staging copy: {e}");
                self.console.warning(&format!(
                    "Could not remove swap staging file {} — it holds pre-swap credentials; \
                     please delete it manually.",
                    path.display()
                ));
            }
        }
    }

    /// Park slots' backup material in files before overlapping writes.
    ///
    /// `material` is `(num, creds, config)` per slot. File-based on every
    /// platform: durability across a process death is the point. Each file
    /// is 0600 from creation in the credentials directory, created
    /// exclusively: a leftover from an interrupted swap may be the only
    /// surviving copy of a credential, so the swap refuses and points at it
    /// instead of writing over it. Any failure removes what this call made
    /// and aborts the swap before anything was overwritten.
    ///
    /// Deliberately not built: a manifest-based auto-recovery (a leftover
    /// cannot cheaply be told apart from post-commit residue, and restoring
    /// credentials on a wrong guess is worse than stopping), and Keychain
    /// staging on macOS (the Keychain is the backend whose mid-write
    /// failures this protects against).
    pub(crate) fn stage_overlap_material(
        &self,
        material: &[(&str, &str, &str)],
    ) -> Result<Staging> {
        let mut staged: Staging = Vec::new();
        for (num, creds, config) in material {
            for (kind, content) in [("creds", creds), ("config", config)] {
                if content.is_empty() {
                    continue;
                }
                let path = self
                    .credentials_dir
                    .join(format!(".swap-staging-{kind}-{num}.json"));
                let written = (|| -> Result<()> {
                    self.env.check_write(&path)?;
                    let mut opts = std::fs::OpenOptions::new();
                    opts.write(true).create_new(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        opts.mode(0o600);
                    }
                    let mut file = match opts.open(&path) {
                        Ok(f) => f,
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                            return Err(Error::Config(format!(
                                "Found leftover staging from an interrupted swap: {}. It \
                                 holds that slot's pre-swap credentials and may be the only \
                                 surviving copy. Verify both accounts still work (`cswap \
                                 list`), then delete the file and retry.",
                                path.display()
                            )));
                        }
                        Err(e) => return Err(e.into()),
                    };
                    // Ours from here: claimed before the write, so a failed
                    // write is removed with the rest.
                    staged.push((format!("{kind}-{num}"), path.clone()));
                    file.write_all(content.as_bytes())?;
                    Ok(())
                })();
                match written {
                    Ok(()) => {}
                    Err(e @ Error::Config(_)) => {
                        self.discard_staging(&staged);
                        return Err(e);
                    }
                    Err(Error::Io(e)) => {
                        self.discard_staging(&staged);
                        return Err(Error::Config(format!(
                            "Could not stage swap material, nothing was changed: {e}"
                        )));
                    }
                    Err(e) => {
                        self.discard_staging(&staged);
                        return Err(e);
                    }
                }
            }
        }
        Ok(staged)
    }

    /// Exchange two slots' session profile directories, best effort.
    ///
    /// A profile that cannot be moved is not rescued: the old slot keys are
    /// pruned afterwards (profiles included), and a missing profile is
    /// re-bootstrapped from the relocated backups, so a skipped move costs at
    /// most that slot's session history.
    pub(crate) fn swap_session_dirs(&self, num_a: &str, email_a: &str, num_b: &str, email_b: &str) {
        let dir_a = self.session_dir(num_a, email_a);
        let dir_b = self.session_dir(num_b, email_b);
        let new_a = self.session_dir(num_b, email_a); // account A's new home
        let new_b = self.session_dir(num_a, email_b); // account B's new home

        let mut staging: Option<PathBuf> = None;
        let rename = |from: &PathBuf, to: &PathBuf| -> Result<()> {
            self.env.check_write(from)?;
            self.env.check_write(to)?;
            std::fs::rename(from, to)?;
            Ok(())
        };
        let moved = (|| -> Result<()> {
            if dir_a.exists() {
                let name = dir_a
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let stage = dir_a.with_file_name(format!("{name}.swapping"));
                rename(&dir_a, &stage)?;
                staging = Some(stage);
            }
            if dir_b.exists() && !new_b.exists() {
                rename(&dir_b, &new_b)?;
            }
            if let Some(stage) = staging.as_ref()
                && !new_a.exists()
            {
                rename(stage, &new_a)?;
                staging = None;
            }
            Ok(())
        })();
        if let Err(e) = moved {
            log::warn!("Session profile move skipped during swap: {e}");
        }
        // Never strand a profile under the staging name.
        if let Some(stage) = staging
            && !dir_a.exists()
        {
            let _ = rename(&stage, &dir_a);
        }
    }

    /// Best-effort restore of both slots after a failed swap mutation.
    ///
    /// Runs only before the commit, so restoring means putting the OLD keys
    /// back. With a shared email the keys fully overlap, so a key whose
    /// original was empty must go back to empty rather than keep the other
    /// account's credential. Every step is attempted; if any fails the staged
    /// pre-swap copies are kept on disk (and named) for manual recovery.
    pub(crate) fn rollback_swap(
        &self,
        a: (&str, &str, &str, &str),
        b: (&str, &str, &str, &str),
        staging: &[(String, PathBuf)],
    ) {
        let (num_a, email_a, creds_a, config_a) = a;
        let (num_b, email_b, creds_b, config_b) = b;
        log::error!("Swap {num_a} <-> {num_b} failed mid-write; restoring both slots");
        let mut failures = 0;
        // Undo the session-profile exchange.
        self.swap_session_dirs(num_b, email_a, num_a, email_b);
        let overlap = email_a == email_b;
        for (kind, num, email, original) in [
            ("creds", num_a, email_a, creds_a),
            ("config", num_a, email_a, config_a),
            ("creds", num_b, email_b, creds_b),
            ("config", num_b, email_b, config_b),
        ] {
            let restored = if !original.is_empty() {
                if kind == "creds" {
                    self.write_account_credentials(num, email, original)
                } else {
                    self.write_account_config(num, email, original)
                }
            } else if overlap {
                // The shared key may hold the other account's material: an
                // originally empty slot must read empty again. Strict, so a
                // failure here counts and the staged copies are kept.
                if kind == "creds" {
                    self.delete_account_credentials_strict(num, email)
                } else {
                    self.delete_config_backup(num, email)
                }
            } else {
                Ok(())
            };
            if let Err(e) = restored {
                failures += 1;
                log::error!("Rollback {kind} restore failed for slot {num}: {e}");
            }
        }
        if !overlap {
            // Drop half-written copies under the new keys; the records still
            // point at the old slots.
            for (num, email) in [(num_b, email_a), (num_a, email_b)] {
                self.delete_account_credentials(num, email);
                if let Err(e) = self.delete_config_backup(num, email) {
                    failures += 1;
                    log::error!("Rollback cleanup failed for slot {num}: {e}");
                }
            }
        }
        if failures == 0 {
            // Both keys hold their exact originals, so the .prev generations
            // the restore writes retained are contamination. (On a partial
            // rollback everything stays, for manual recovery.)
            for (num, email, original) in [(num_a, email_a, creds_a), (num_b, email_b, creds_b)] {
                if !original.is_empty() {
                    self.store.delete_previous_backup(num, email);
                }
            }
        }
        if !staging.is_empty() {
            if failures > 0 {
                let kept: Vec<String> = staging
                    .iter()
                    .map(|(_, p)| p.display().to_string())
                    .collect();
                let kept = kept.join(", ");
                log::error!(
                    "Rollback incomplete — staged pre-swap copies kept for manual recovery: {kept}"
                );
                self.console.warning(&format!(
                    "Swap rollback was incomplete; your pre-swap credentials are preserved \
                     in: {kept}"
                ));
            } else {
                self.discard_staging(staging);
            }
        }
    }

    /// Assign `account` (NUM|EMAIL|ALIAS) to slot number `target`: the
    /// general form of swap.
    ///
    /// - `target` is the account's current slot: a no-op.
    /// - `target` is empty: the account is relocated there and its old slot
    ///   freed (what swap cannot express).
    /// - `target` is occupied: the two trade places exactly like swap.
    ///
    /// Numbers may be sparse, so any positive number up to 99 (or the
    /// current highest slot, if the table grew past that) is legal. The cap
    /// exists because `add` numbers from the max: a stray huge target would
    /// inflate every future account number.
    ///
    /// Returns `(source_num, target_num, swapped)`.
    pub fn move_account(&self, account: &str, target: &str) -> Result<(String, String, bool)> {
        self.refuse_session_shell()?;
        if !self.sequence_file.exists() {
            return Err(Error::Config("No accounts are managed yet".into()));
        }
        let target = target.trim();
        let stripped = target.trim_start_matches('0');
        if !is_digits(target) || stripped.is_empty() {
            return Err(Error::Validation(format!(
                "Target slot must be a positive slot number, got: {} (use `swap` to trade \
                 two accounts by identifier)",
                pyjson::str_repr(target)
            )));
        }
        let target = stripped.to_owned(); // "01" -> "1"

        // Resolution and dispatch happen inside the same lock acquisition as
        // the mutation: a number resolved outside it could be renumbered by a
        // concurrent swap or move.
        let _lock = self.account_lock()?;
        self.get_sequence_data_migrated()?;
        let num_src = self.require_identifier(account)?;
        let data = self.get_sequence_data()?.unwrap_or_default();
        if record_of(&data, &num_src).is_none() {
            return Err(Error::AccountNotFound(format!(
                "Account-{num_src} does not exist"
            )));
        }
        let max_slot = accounts_of(&data)
            .map(|a| {
                a.keys()
                    .filter(|n| is_digits(n))
                    .filter_map(|n| n.parse::<u64>().ok())
                    .max()
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        let cap = max_slot.max(99);
        if target.parse::<u64>().map_or(true, |t| t > cap) {
            return Err(Error::Validation(format!(
                "Target slot {target} is out of range (1-{cap}): new accounts are numbered \
                 from the highest slot, so a large target would inflate future account \
                 numbers"
            )));
        }
        if num_src == target {
            return Ok((num_src, target, false));
        }
        if record_of(&data, &target).is_some() {
            self.swap_accounts_locked(&num_src, &target)?;
            return Ok((num_src, target, true));
        }
        self.relocate_locked(&num_src, &target)?;
        Ok((num_src, target, false))
    }

    /// Move one account from `num_src` to the empty slot `target`; the
    /// caller holds the account lock.
    ///
    /// The one-way counterpart of [`Switcher::swap_accounts_locked`].
    /// `target` being empty is re-checked as an invariant. No rollback is
    /// needed: before the commit the old keys are untouched (strays under the
    /// target key are cleaned on failure), after it only cleanup remains.
    pub fn relocate_locked(&self, num_src: &str, target: &str) -> Result<()> {
        let mut data = self.get_sequence_data()?.unwrap_or_default();
        let record = record_of(&data, num_src)
            .cloned()
            .ok_or_else(|| Error::AccountNotFound(format!("Account-{num_src} does not exist")))?;
        if record_of(&data, target).is_some() {
            return Err(Error::Validation(format!(
                "Slot {target} is already occupied — retry the move"
            )));
        }
        let email = str_field(&record, "email").to_owned();
        self.ensure_no_live_session(num_src, &email, "--move-account")?;
        let org_uuid = str_field(&record, "organizationUuid").to_owned();
        self.adopt_before_relocation(num_src, &email, &org_uuid, "--move-account")?;

        let creds = self.read_backup_or_abort(num_src, &email)?;
        let config = self.read_account_config(num_src, &email)?;

        let src_dir = self.session_dir(num_src, &email);
        let dst_dir = self.session_dir(target, &email);
        let mutation = (|| -> Result<()> {
            // Move the profile, best effort: one that cannot be moved is
            // pruned below with the old slot's backups and re-bootstrapped
            // from the relocated backups.
            if src_dir.exists() && !dst_dir.exists() {
                let moved = self
                    .env
                    .check_write(&dst_dir)
                    .and_then(|()| Ok(std::fs::rename(&src_dir, &dst_dir)?));
                if let Err(e) = moved {
                    log::warn!("Session profile move skipped during move: {e}");
                }
            }
            // Set the target key to the account's exact state: an unbacked
            // account must not adopt stale material a crash left there.
            if creds.is_empty() {
                self.delete_account_credentials_strict(target, &email)?;
            } else {
                self.write_account_credentials(target, &email, &creds)?;
            }
            if config.is_empty() {
                self.delete_config_backup(target, &email)?;
            } else {
                self.write_account_config(target, &email, &config)?;
            }
            if let Some(accounts) = data.get_mut("accounts").and_then(Value::as_object_mut) {
                accounts.insert(target.to_owned(), Value::Object(record.clone()));
                accounts.shift_remove(num_src);
            }
            let (int_src, int_target) = (parse_slot(num_src), parse_slot(target));
            renumber_sequence(&mut data, |n| {
                if Some(n) == int_src {
                    int_target
                } else {
                    Some(n)
                }
            });
            let active = data.get("activeAccountNumber").and_then(Value::as_i64);
            if active.is_some() && active == int_src {
                data.insert("activeAccountNumber".into(), opt_int(int_target));
            }
            touch(self, &mut data);
            // The commit point.
            self.write_json(&self.sequence_file, &data)
        })();
        if let Err(e) = mutation {
            // The records still point at num_src and its keys are untouched:
            // drop strays under the target key and put the profile back.
            self.delete_account_credentials(target, &email);
            let cleanup = self.delete_config_backup(target, &email).and_then(|()| {
                if dst_dir.exists() && !src_dir.exists() {
                    self.env.check_write(&src_dir)?;
                    std::fs::rename(&dst_dir, &src_dir)?;
                }
                Ok(())
            });
            if let Err(c) = cleanup {
                log::error!("Cleanup after failed move incomplete: {c}");
            }
            return Err(e);
        }

        // Post-commit: clear the old keys, best effort. A failure leaks a
        // stale backup under the freed number (logged loudly: it would poison
        // a future same-email account landing there).
        if let Err(e) = self.delete_account_files(num_src, &email) {
            log::error!("Stale backup left under old key {num_src} ({email}): {e}");
        }
        if !creds.is_empty() {
            // A .prev retained while overwriting a stale target key holds that
            // stale material, not this account's history.
            self.store.delete_previous_backup(target, &email);
        }
        log::info!("Moved slot: {num_src} ({email}) -> {target}");
        Ok(())
    }
}

/// A slot number as the integer `sequence` stores.
fn parse_slot(num: &str) -> Option<i64> {
    num.parse().ok()
}

fn opt_int(n: Option<i64>) -> Value {
    n.map_or(Value::Null, Value::from)
}
