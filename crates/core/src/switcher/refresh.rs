//! The active account's usage fetch, which refreshes an expired token under
//! Claude Code's own lock protocol, and the resync of a slot backup after a
//! rotation that completed elsewhere. Ports `_fetch_active_usage`,
//! `_resync_rotated_backup` and the `_provenance_warned` / `_probe_verdicts`
//! bookkeeping.
//!
//! This is the one place a network request runs under a lock: the refresh
//! POST of the active account's expired token is made inside Claude Code's
//! credential lock, exactly as Claude Code itself does, so a concurrently
//! refreshing Claude Code is serialised against it and adopts the rotation.

use serde_json::{Map, Value};

use super::format::fingerprint_head;
use super::{Fault, Switcher, UsageCall};
use crate::claude_locks::{self, claude_config_lock, claude_credentials_lock};
use crate::json_output::{
    USAGE_FOREIGN_CREDENTIAL, USAGE_KEYCHAIN_UNAVAILABLE, USAGE_NO_CREDENTIALS, USAGE_TOKEN_EXPIRED,
};
use crate::locking::{DEFAULT_TIMEOUT, FileLock};
use crate::oauth::{self, credential_fingerprint, extract_oauth_data, truthy};
use crate::usage_store::FetchRecord;
use crate::{Error, Result};

/// Whether an OAuth object carries a truthy `key`.
pub(crate) fn has(o: &Map<String, Value>, key: &str) -> bool {
    o.get(key).is_some_and(truthy)
}

/// Whether an OAuth object carries both an access and a refresh token.
pub(crate) fn full_pair(o: Option<&Map<String, Value>>) -> bool {
    o.is_some_and(|o| has(o, "accessToken") && has(o, "refreshToken"))
}

/// What the locked section decided.
enum Locked {
    /// Defer to the next pass.
    Defer,
    /// Return this record.
    Done(FetchRecord),
    /// Fetch usage with this credential.
    Fetch(String),
}

impl Switcher {
    /// The ownership verdict memoised for a lineage, if any.
    pub(crate) fn probe_verdict(&self, account_num: &str, email: &str, fp: &str) -> Option<bool> {
        let key = self.lineage_key(account_num, email, fp).ok()?;
        self.probe_verdicts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .copied()
    }

    /// Memoise an ownership verdict for a lineage.
    pub(crate) fn set_probe_verdict(&self, account_num: &str, email: &str, fp: &str, v: bool) {
        if let Ok(key) = self.lineage_key(account_num, email, fp) {
            self.probe_verdicts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, v);
        }
    }

    /// Record a provenance condition; true the first time it is seen.
    fn warn_once(&self, account_num: &str, email: &str, condition: &str) -> bool {
        self.provenance_warned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((account_num.into(), email.into(), condition.into()))
    }

    fn clear_warned(&self, account_num: &str, email: &str, condition: &str) {
        self.provenance_warned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(account_num.into(), email.into(), condition.into()));
    }

    /// Usage fetch for the active/default account, refreshing an expired
    /// token under Claude Code's own lock protocol.
    ///
    /// Claude Code 2.1.218 is built to *adopt* an externally rotated
    /// credential rather than collide with it: its refresh takes the
    /// `.oauth_refresh.lock` + legacy `.claude.lock` pair, re-reads the store
    /// under the lock, and skips the network call when the token already
    /// changed; its 401 path re-reads the store before forcing re-auth. So a
    /// rotation performed under those same locks (re-check, POST, persist,
    /// release, all inside) is serialised against a live Claude Code and then
    /// adopted by it. An owner being present is therefore no reason to leave
    /// an expired token dead.
    ///
    /// Two invariants:
    ///
    /// - **Provenance (issue #117)**: a live credential is only CONSUMED (its
    ///   grant POSTed) or WRITTEN into the slot backup when its lineage is
    ///   attributed to the slot: backup-lineage match, a profile verdict
    ///   from the fresh pass ([`Switcher::resync_rotated_backup`]), or a
    ///   refresh POST of our own (memoised in `probe_verdicts`).
    ///   Unattributable live bytes are never consumed or persisted, but when
    ///   they are dead (expired) and the slot's own backup still holds a
    ///   usable credential, the backup is restored to the live store (the
    ///   backup is by definition the slot's credential; measured field case:
    ///   a stale cross-machine sync landing an already-superseded
    ///   credential).
    /// - **Never discard a consumed generation**: once the refresh grant is
    ///   POSTed, the successor is persisted unconditionally (active store and
    ///   slot backup; the backup survives a failing live write). A consumed
    ///   generation left as the live credential is the account-death shape:
    ///   the token endpoint rejects its reuse (verified: `invalid_grant` on
    ///   re-presentation, siblings unaffected).
    ///
    /// Never fails: every error becomes a record.
    pub fn fetch_active_usage(
        &self,
        account_num: &str,
        email: &str,
        creds: &str,
        org_uuid: &str,
        last_usage: Option<&Value>,
    ) -> FetchRecord {
        let Some(oauth_data) = extract_oauth_data(creds).filter(|o| has(o, "accessToken")) else {
            return FetchRecord::sentinel(USAGE_NO_CREDENTIALS);
        };
        // Every defer before the grant is consumed routes through this: a
        // genuinely expired token earns the sentinel, but a locally-valid
        // server-401'd one (`force_refresh` set) surfaces its 401 record, so
        // the store paces retries with backoff and strike accounting instead
        // of mislabelling an unexpired token "token expired".
        let defer = |record: Option<FetchRecord>| {
            record.unwrap_or_else(|| FetchRecord::sentinel(USAGE_TOKEN_EXPIRED))
        };
        let now = self.env.clock.now();
        let call = |credentials| UsageCall {
            account_num,
            email,
            credentials,
            is_active: true,
            last_usage,
            via_gate: false,
        };

        let mut force_refresh: Option<FetchRecord> = None;
        if !oauth::is_oauth_token_expired(oauth_data.get("expiresAt"), now) {
            let outcome = self.try_fetch_usage(&call(creds));
            if outcome.error.as_deref() != Some("http-401") {
                if outcome.usage.is_some() {
                    // The server just accepted this credential. If its lineage
                    // differs from the slot backup, Claude Code rotated during
                    // normal use and nothing resynced the backup: at the next
                    // expiry the recovery branch would POST the consumed
                    // predecessor. Resync now, but never from a DEGRADED read:
                    // the Keychain-fallback plaintext may itself be the
                    // consumed predecessor (still server-valid for its access
                    // token's tail), and writing it would clobber a fresher
                    // backup.
                    if !self.active_read_degraded() {
                        self.resync_rotated_backup(account_num, email, org_uuid, creds);
                    }
                    let fp = credential_fingerprint(creds).unwrap_or_default();
                    if self.probe_verdict(account_num, email, &fp) == Some(false) {
                        // The probe just proved the served credential is
                        // another account's: its quota is not this slot's.
                        // The sentinel reads as unknown headroom to
                        // auto-switch, whose failover stashes the foreign
                        // credential and restores the slot's backup.
                        return FetchRecord::sentinel(USAGE_FOREIGN_CREDENTIAL);
                    }
                }
                return FetchRecord {
                    usage: outcome.usage,
                    error: outcome.error,
                    retry_after_s: outcome.retry_after_s,
                    ..Default::default()
                };
            }
            // A locally-valid token the server rejects: revoked out-of-band
            // (measured: a sibling machine rotating a synced lineage kills the
            // predecessor access token before its expiresAt) or clock skew.
            // Mirror Claude Code's own 401 reaction, a refresh. Kept as the
            // fallback record: with no recovery path the 401 must reach the
            // store as an error, not a "token expired" sentinel.
            force_refresh = Some(FetchRecord::failure(
                outcome.error.as_deref().unwrap_or_default(),
                outcome.retry_after_s,
            ));
        }

        // Before any recovery that would CONSUME a refresh token: a degraded
        // read may be serving a stale generation. On macOS Claude Code rotates
        // Keychain-only, so the plaintext file and the slot backup can both
        // hold the consumed predecessor and agree with each other; POSTing it
        // yields invalid_grant and a false strike on a live account (measured
        // field incident). Consumption waits until the Keychain reads again.
        if self.active_read_degraded() {
            return defer(
                force_refresh.or_else(|| Some(FetchRecord::sentinel(USAGE_KEYCHAIN_UNAVAILABLE))),
            );
        }

        // Store-resolution parity, the consume gate's refusal: with
        // CLAUDE_SECURESTORAGE_CONFIG_DIR set, Claude Code reads and writes a
        // redirected store while this path resolves the default one, so the
        // copy about to be consumed is the stale predecessor by construction.
        if self
            .env
            .var_nonempty("CLAUDE_SECURESTORAGE_CONFIG_DIR")
            .is_some()
        {
            log::warn!(
                "CLAUDE_SECURESTORAGE_CONFIG_DIR is set; cswap mirrors it when capturing a \
                 credential but not when refreshing one, so refusing to refresh account \
                 {account_num}'s active credential (unset the variable or run from a normal \
                 shell)."
            );
            return FetchRecord::failure("store-unmirrored", None);
        }

        // Attribution against the slot's stored backup decides HOW to
        // recover, never whether to give up outright: attributable live ->
        // refresh it; unattributable live but usable backup -> restore the
        // backup (the stranded-live and stale-sync shapes both heal here).
        let backup = self.read_account_credentials(account_num, email);
        let backup_fp = credential_fingerprint(&backup);
        let backup_oauth = extract_oauth_data(&backup);
        let backup_usable = full_pair(backup_oauth.as_ref());
        let attributable = creds == backup || credential_fingerprint(creds) == backup_fp;
        if !attributable && !backup_usable {
            if self.warn_once(account_num, email, "unattributable") {
                log::warn!(
                    "Active credential does not match Account-{account_num}'s stored backup and \
                     the backup is unusable; cannot refresh (provenance unknown)."
                );
            }
            return defer(force_refresh);
        }
        self.clear_warned(account_num, email, "unattributable");

        let ctx = Recovery {
            account_num,
            email,
            org_uuid,
            creds,
            backup: &backup,
            backup_fp: backup_fp.as_deref(),
            backup_oauth: backup_oauth.as_ref(),
            backup_usable,
            forced: force_refresh.is_some(),
        };
        let working = match self.recover_locked(&ctx) {
            Ok(Locked::Defer) => return defer(force_refresh),
            Ok(Locked::Done(record)) => return record,
            Ok(Locked::Fetch(working)) => working,
            Err(Error::Lock(_) | Error::ClaudeCodeLockTimeout(_)) => {
                // A live holder: Claude Code mid-refresh, or another cswap
                // operation holding the account lock. The credential is being
                // handled; try again next tick rather than steal or wait.
                log::info!(
                    "Credential locks held elsewhere; deferring the active-token refresh for \
                     account {account_num} to the next pass."
                );
                return defer(force_refresh);
            }
            Err(e) => {
                // Never fail into the collect pass (a failing worker would
                // cost every account its result). Config and lock-file I/O
                // errors land here.
                log::warn!(
                    "Active-token refresh for account {account_num} failed unexpectedly; \
                     deferring to the next pass. ({e})"
                );
                return defer(force_refresh);
            }
        };

        let outcome = self.try_fetch_usage(&call(&working));
        FetchRecord {
            usage: outcome.usage,
            error: outcome.error,
            retry_after_s: outcome.retry_after_s,
            ..Default::default()
        }
    }

    /// Claude Code's own sequence: locks, re-read, decide, POST, persist
    /// unconditionally, release.
    ///
    /// Lock order matches the switch path: the slot's consume lock (the
    /// gate's order, since this path can POST the slot's BACKUP refresh token
    /// and the gate releases the account lock across its own POST; measured:
    /// with `.consume-N.lock` held by another process, an unguarded path
    /// still POSTed), cswap's account lock (excludes swap/move relocations),
    /// then Claude Code's credential locks (exclude a concurrently refreshing
    /// Claude Code). The config lock is NOT held across the POST: Claude Code
    /// holds only the credential locks across its own, and its config save
    /// has a ~10 s retry budget a slow POST could exhaust. It is narrowed to
    /// the live-store write, the one step that can touch `~/.claude.json`.
    fn recover_locked(&self, c: &Recovery<'_>) -> Result<Locked> {
        let Recovery {
            account_num, email, ..
        } = *c;
        let defer = Ok(Locked::Defer);
        if self.fault(Fault::ConsumeLock { account_num }).is_err() {
            return Err(Error::Lock("consume lock held (injected)".into()));
        }
        let _consume = FileLock::hold(
            &self.env,
            &self
                .credentials_dir
                .join(format!(".consume-{account_num}.lock")),
            DEFAULT_TIMEOUT,
        )?;
        let _account = self.account_lock()?;
        let _claude = claude_credentials_lock(&self.env, claude_locks::DEFAULT_TIMEOUT)?;

        let Some(live) = self.read_credentials() else {
            // A read ERROR, not absence: the store may hold a newer credential
            // we cannot see, and guessing could consume a superseded grant.
            return defer;
        };
        let live_oauth = if live.is_empty() {
            None
        } else {
            extract_oauth_data(&live)
        };
        // Under-lock guards against a `cswap switch` or `/login` completing
        // since the attribution above. Identity (config email AND org) moves
        // on a switch or login, not on a rotation: a mismatch means nothing
        // here is ours. It runs even for an empty or non-OAuth live blob (a
        // switch to an API-key account leaves exactly that). An empty live
        // WITH our identity (Claude Code cleared the credential) is a
        // recovery case.
        if !self.live_identity_matches(email, c.org_uuid) {
            return defer;
        }
        let now = self.env.clock.now();
        let live_fp = credential_fingerprint(&live);
        if live != c.creds
            // A Claude Code invalid_grant wipe empties the token fields in
            // place but keeps metadata (observed on 2.1.181), and an external
            // writer can land an accessToken-only blob: a "non-expired" look
            // without a full pair must not be adopted.
            && full_pair(live_oauth.as_ref())
            && !oauth::is_oauth_token_expired(
                live_oauth.as_ref().and_then(|o| o.get("expiresAt")),
                now,
            )
        {
            return Ok(self.adopt_rotated_live(c, live, live_fp.as_deref()));
        }
        self.consume_or_restore(c, &live, live_oauth.as_ref(), live_fp.as_deref())
    }

    /// Someone (a live Claude Code) already rotated the token: adopt it and
    /// consume nothing, Claude Code's race-resolved path. The slot backup is
    /// resynced only when the lineage is attributable NOW (backup lineage, or
    /// a memoised verdict): a foreign fresh credential under a stale config
    /// satisfies every local condition here, and writing it would destroy
    /// the slot's refresh token. An unverified lineage is adopted for usage
    /// only (no network under these locks); the next pass's profile check
    /// heals the backup one pass late.
    fn adopt_rotated_live(&self, c: &Recovery<'_>, live: String, live_fp: Option<&str>) -> Locked {
        let (account_num, email) = (c.account_num, c.email);
        let verdict = self.probe_verdict(account_num, email, live_fp.unwrap_or_default());
        if verdict == Some(false) {
            // Known-foreign: neither adopt nor serve usage mislabelled as this
            // slot's. The foreign sentinel (not a defer) so auto-switch fails
            // over: the switch is what repairs the drift.
            return Locked::Done(FetchRecord::sentinel(USAGE_FOREIGN_CREDENTIAL));
        }
        if verdict == Some(true) || live_fp == c.backup_fp {
            if self
                .write_account_credentials(account_num, email, &live)
                .is_err()
            {
                log::warn!(
                    "Backup resync after adopting a rotated credential failed for account \
                     {account_num}; the next expiry may refuse to refresh until a switch \
                     resyncs it."
                );
            }
        } else {
            log::debug!(
                "Adopted a rotated live credential for account {account_num} without a lineage \
                 verdict; backup resync deferred to the next fresh pass's ownership check."
            );
        }
        Locked::Fetch(live)
    }

    /// Pick the credential whose grant may be consumed, then restore or
    /// refresh, and persist.
    fn consume_or_restore(
        &self,
        c: &Recovery<'_>,
        live: &str,
        live_oauth: Option<&Map<String, Value>>,
        live_fp: Option<&str>,
    ) -> Result<Locked> {
        let (account_num, email) = (c.account_num, c.email);
        let defer = Ok(Locked::Defer);
        let fallback = || {
            if c.backup_usable {
                c.backup.to_owned()
            } else {
                c.creds.to_owned()
            }
        };
        let refresh_input: String = if live_oauth.is_some() && live_fp == c.backup_fp {
            // Live is the slot's own lineage (possibly drifted): its bytes
            // are the freshest copy of the grant.
            if live_oauth.is_some_and(|o| has(o, "refreshToken")) {
                live.to_owned()
            } else {
                fallback()
            }
        } else if live.is_empty() {
            // Claude Code cleared the live store: recover from the backup.
            fallback()
        } else if live == c.creds {
            // Nothing moved since the collector read, but the bytes are not
            // the backup's lineage. The generation order (expiresAt moves
            // forward on every rotation) SELECTS a candidate; only an
            // ownership verdict LICENSES consuming it:
            // - backup newer: live is a stranded consumed generation or a
            //   stale external sync; restore or refresh from the backup;
            // - live newer and attributed by this process: POST live;
            // - live newer but unattributed: could be a foreign credential
            //   under a stale config; defer to Claude Code's next use.
            let exp = |o: Option<&Map<String, Value>>| {
                o.and_then(|o| o.get("expiresAt"))
                    .and_then(|v| oauth::number_like(Some(v)))
                    .unwrap_or(0.0)
            };
            if live_oauth.is_some_and(|o| has(o, "refreshToken"))
                && exp(live_oauth) > exp(c.backup_oauth)
            {
                if self.probe_verdict(account_num, email, live_fp.unwrap_or_default()) == Some(true)
                {
                    live.to_owned()
                } else {
                    if self.warn_once(account_num, email, "expiry-unattributed") {
                        log::warn!(
                            "Live credential is newer than Account-{account_num}'s backup but \
                             its ownership is unverified; refresh deferred to Claude Code's \
                             next use."
                        );
                    }
                    return defer;
                }
            } else {
                fallback()
            }
        } else {
            // Live moved mid-flight to bytes that are neither what the
            // collector read nor the backup's lineage: another actor is
            // mutating the store right now.
            return defer;
        };

        let now = self.env.clock.now();
        let input_oauth = extract_oauth_data(&refresh_input);
        let mut posted = false;
        let restoring = refresh_input == c.backup
            && c.backup_usable
            && !c.forced
            && input_oauth
                .as_ref()
                .is_some_and(|o| !oauth::is_oauth_token_expired(o.get("expiresAt"), now));
        let working = if restoring {
            // The backup already holds a live, unexpired credential (a prior
            // locked refresh persisted it but the live write failed, leaving
            // the live store on the consumed generation). Restore it: no POST.
            c.backup.to_owned()
        } else {
            // The POST runs under the account lock, which `cswap switch`
            // waits 10 s for, and Claude Code's credential locks: bounded well
            // inside that budget, so a concurrent switch waits out the tail
            // instead of failing.
            log::info!(
                "Refresh starting for account {account_num} ({}).",
                fingerprint_head(credential_fingerprint(&refresh_input).as_deref())
            );
            let result = self.post_refresh_with(&refresh_input, REFRESH_UNDER_LOCK);
            if result.error.is_some() || result.credentials.as_deref().is_none_or(str::is_empty) {
                log::info!(
                    "Refresh for account {account_num} ended without a successor ({}).",
                    result.error.as_deref().unwrap_or("empty reply")
                );
            }
            let error = result.error.as_deref();
            let empty = result.credentials.as_deref().is_none_or(str::is_empty);
            if matches!(error, Some("invalid_grant" | "no_refresh_token"))
                || (error.is_none() && empty)
            {
                // Permanently unrefreshable. Before condemning, re-read the
                // SOURCE the POSTed bytes came from: a lineage that moved
                // while our POST was in flight means we consumed a superseded
                // copy, evidence about OUR bytes, not the slot. Like with
                // like: backup input against the backup, live input against
                // the live store (comparing a backup input to the live store
                // would read "moved" every pass and keep a dead lineage out
                // of quarantine forever). Local reads only.
                let source_now = if refresh_input == c.backup {
                    self.read_account_credentials(account_num, email)
                } else {
                    self.read_credentials().unwrap_or_default()
                };
                let moved = !source_now.is_empty()
                    && credential_fingerprint(&source_now)
                        != credential_fingerprint(&refresh_input);
                if moved {
                    return Ok(Locked::Done(FetchRecord::failure("refresh-failed", None)));
                }
                // An ERROR, so the store advances the strike, backs off, and
                // the quarantine scan flips the account to "re-login needed";
                // the strike binds to the consumed generation.
                return Ok(Locked::Done(FetchRecord {
                    error: Some(error.unwrap_or("invalid_grant").to_owned()),
                    struck_fp: credential_fingerprint(&refresh_input),
                    ..Default::default()
                }));
            }
            if error.is_some() {
                // Transient (network) failure: the store backs off.
                return Ok(Locked::Done(FetchRecord::failure("refresh-failed", None)));
            }
            let working = result.credentials.unwrap_or_default();
            posted = true;
            // Our own POST produced this lineage: self-attributed. The
            // verdict lets the next expiry consume it if the backup write
            // below fails.
            self.set_probe_verdict(
                account_num,
                email,
                &credential_fingerprint(&working).unwrap_or_default(),
                true,
            );
            self.clear_warned(account_num, email, "expiry-unattributed");
            working
        };

        // After a POST the grant is consumed and the successor MUST survive
        // in at least one store: attempt both, tolerate either failing alone.
        // A restore's backup already holds it; only the live store needs it.
        let mut backup_ok = true;
        if !restoring
            && self
                .write_account_credentials(account_num, email, &working)
                .is_err()
        {
            backup_ok = false;
            log::warn!(
                "Backup write failed after a consumed refresh for account {account_num}; \
                 attempting the active store."
            );
        }
        // A successor built from the backup (or the collector's read) carries
        // that snapshot's shared fields (mcpOAuth, ...); the live store's are
        // current. A config-lock timeout here is a live-write failure (the
        // grant is already consumed), not a defer.
        let live_write = if refresh_input != live {
            self.prepare_credentials_for_activation(&working, Some(live))
        } else {
            working.clone()
        };
        let live_ok = claude_config_lock(&self.env, claude_locks::DEFAULT_TIMEOUT)
            .and_then(|_config| self.write_credentials(&live_write))
            .is_ok();
        if !live_ok {
            log::warn!(
                "Active-store write failed after a {} for account {account_num}{}.",
                if restoring {
                    "backup restore"
                } else {
                    "consumed refresh"
                },
                if backup_ok {
                    ""
                } else {
                    "; the rotated credential was NOT persisted anywhere — re-login may be \
                     required"
                }
            );
        }
        if posted && (backup_ok || live_ok) {
            log::info!(
                "Refresh for account {account_num} saved its successor ({}).",
                fingerprint_head(credential_fingerprint(&working).as_deref())
            );
        }
        if !live_ok {
            // Live still holds the dead token: serve no usage for a
            // credential Claude Code cannot use.
            return Ok(Locked::Done(FetchRecord::sentinel(USAGE_TOKEN_EXPIRED)));
        }
        Ok(Locked::Fetch(working))
    }

    /// Resync the slot backup after a rotation that completed elsewhere.
    ///
    /// The fresh-token fast path serves usage off a credential the server
    /// just accepted. When its lineage differs from the backup, Claude Code
    /// rotated during normal use and nothing resynced the backup: the backup
    /// still holds the consumed predecessor, and the next expiry's recovery
    /// would POST that dead grant. This is the adopt branch's resync extended
    /// to a rotation that already completed: same identity re-check, same
    /// full-pair guard, same locks.
    ///
    /// The config identity alone cannot attribute the drifted bytes: a
    /// foreign credential can occupy the live store while `~/.claude.json`
    /// still names this slot (partial cross-machine sync; a poll landing
    /// inside `/login`'s non-atomic write), and writing it would destroy the
    /// slot's only refresh token. So the drifted lineage (the empty-backup
    /// seeding case included) is attributed by the profile endpoint first:
    /// probed here, before any lock, while the access token is known-fresh.
    /// Definitive verdicts are memoised per lineage.
    ///
    /// [`Switcher::save_active_login`] calls this before any usage request,
    /// for a quarantined slot's new login.
    ///
    /// Best-effort and never fails: lock contention, a read error, a moved
    /// identity or an unreachable profile endpoint leave the backup stale,
    /// and the recovery branch consumes nothing it cannot attribute.
    pub fn resync_rotated_backup(
        &self,
        account_num: &str,
        email: &str,
        org_uuid: &str,
        creds: &str,
    ) {
        match self.resync_rotated_backup_inner(account_num, email, org_uuid, creds) {
            Ok(()) | Err(Error::Lock(_) | Error::ClaudeCodeLockTimeout(_)) => {}
            Err(e) => log::warn!(
                "Backup resync for account {account_num} failed; the recovery branch's \
                 newer-generation check still guards the next expiry. ({e})"
            ),
        }
    }

    fn resync_rotated_backup_inner(
        &self,
        account_num: &str,
        email: &str,
        org_uuid: &str,
        creds: &str,
    ) -> Result<()> {
        if !full_pair(extract_oauth_data(creds).as_ref()) {
            return Ok(()); // never seed a backup with a partial pair
        }
        let backup = self.read_account_credentials(account_num, email);
        let fp = credential_fingerprint(creds);
        if !backup.is_empty() && fp == credential_fingerprint(&backup) {
            return Ok(()); // same lineage: nothing drifted
        }
        let fp = fp.unwrap_or_default();
        match self.probe_verdict(account_num, email, &fp) {
            Some(false) => return Ok(()), // known-foreign; already warned
            Some(true) => {}
            None => {
                let token = oauth::extract_access_token(creds).unwrap_or_default();
                let Some(resolved) = self.fetch_oauth_profile(&token) else {
                    log::debug!(
                        "Ownership probe for account {account_num}'s drifted live credential \
                         failed; resync skipped this pass."
                    );
                    return Ok(());
                };
                let Some(matched) = self.resolved_matches_slot_identity(account_num, &resolved)?
                else {
                    log::debug!(
                        "Ownership of account {account_num}'s drifted live credential is \
                         unverifiable (no stored uuid, partial profile); resync skipped this \
                         pass."
                    );
                    return Ok(());
                };
                // Keyed AFTER the match: an email-path affirmation just
                // backfilled the slot uuid, and the verdict must live under
                // the identity later consults rebuild.
                self.set_probe_verdict(account_num, email, &fp, matched);
                if !matched {
                    if self.warn_once(account_num, email, "resync") {
                        log::warn!(
                            "Live credential resolves to a different account than \
                             Account-{account_num}'s identity; backup left untouched (foreign \
                             credential under a stale config)."
                        );
                    }
                    return Ok(());
                }
                self.clear_warned(account_num, email, "resync");
            }
        }
        let _account = self.account_lock()?;
        let _claude = claude_credentials_lock(&self.env, claude_locks::DEFAULT_TIMEOUT)?;
        // A switch or login landing in the gap: the live store is no longer
        // this account's.
        if !self.live_identity_matches(email, org_uuid) {
            return Ok(());
        }
        // Slot mutations hold the account lock, so rebuilding the key here
        // revalidates that the slot still IS the account the probe affirmed.
        if self.probe_verdict(account_num, email, &fp) != Some(true) {
            return Ok(());
        }
        // The live store must still carry the served lineage with a full
        // pair: the fingerprint covers the refresh token, so the bytes written
        // share the probed lineage even if the access token moved since.
        let Some(live) = self.read_credentials().filter(|l| !l.is_empty()) else {
            return Ok(());
        };
        if !(full_pair(extract_oauth_data(&live).as_ref())
            && credential_fingerprint(&live).as_deref() == Some(fp.as_str()))
        {
            return Ok(());
        }
        self.write_account_credentials(account_num, email, &live)?;
        log::info!(
            "Resynced account {account_num}'s backup to the rotated live credential (rotation \
             completed outside a collect pass)."
        );
        Ok(())
    }
}

/// The refresh POST's bound when it runs under the account lock, well inside
/// the 10 s a concurrent `cswap switch` waits for that lock.
pub const REFRESH_UNDER_LOCK: std::time::Duration = std::time::Duration::from_secs(6);

/// What the pre-lock attribution read, handed to the locked section.
#[derive(Clone, Copy)]
struct Recovery<'a> {
    account_num: &'a str,
    email: &'a str,
    org_uuid: &'a str,
    /// What the collector read as the live credential.
    creds: &'a str,
    backup: &'a str,
    backup_fp: Option<&'a str>,
    backup_oauth: Option<&'a Map<String, Value>>,
    backup_usable: bool,
    /// The server 401'd a locally-valid token.
    forced: bool,
}
