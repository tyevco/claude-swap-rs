//! Guards `add_account` and `add_account_from_token` run before they store a
//! credential: the stored token must be the account's own, must not have
//! rotated or changed hands while it was being verified, and must be the
//! kind of credential the command adds.

use super::Switcher;
use crate::credentials::looks_like_api_key;
use crate::{Error, Result, oauth};

impl Switcher {
    /// Refuse when the active identity moved during the ownership check.
    ///
    /// `add_account` verifies a credential over the network and then reads
    /// `.claude.json` again for the bytes it stores. A `/login` landing in
    /// that window puts one account's identity on another's credential: the
    /// same labelled-one, contains-another shape
    /// [`Switcher::reject_foreign_credential_capture`] closes, by a different
    /// door. Both write paths need it: no `slot` on a registered account is
    /// the branch the menu bar, the TUI and a bare `--add-account` take.
    pub fn reject_identity_drift_since_verify(
        &self,
        verified: &(String, String, String),
    ) -> Result<()> {
        let now = self.get_current_identity_triple();
        if now.as_ref() == Some(verified) {
            return Ok(());
        }
        let now_email = now
            .map(|(email, _, _)| email)
            .filter(|e| !e.is_empty())
            .unwrap_or_else(|| "unknown".into());
        Err(Error::Config(format!(
            "The active account changed while {} was being verified (now {now_email}). \
             Nothing was changed. Re-run when no other login is in flight.",
            verified.0
        )))
    }

    /// Refuse when the credential store rotated during the ownership check.
    ///
    /// The identity guard sees a `/login` because that moves `oauthAccount`.
    /// A plain refresh of the SAME account does not: only the credential
    /// moved. Storing the pre-refresh bytes hands the slot a generation the
    /// server has already retired, so its next refresh gets `invalid_grant`.
    ///
    /// [`oauth::credential_fingerprint`] is lineage identity (it hashes the
    /// refresh token), so an access-token-only rotation compares equal on
    /// purpose: a difference means the lineage advanced.
    ///
    /// Unreadable is unverifiable, not a refusal: this can only ever add a
    /// refusal, and a store that cannot be re-read is the fail-open case the
    /// ownership guard already treats that way.
    pub fn reject_credential_drift_since_verify(&self, verified: &str) -> Result<()> {
        let now = match self.read_capture_credentials() {
            Ok(Some(now)) if !now.is_empty() => now,
            _ => return Ok(()),
        };
        let before = oauth::credential_fingerprint(verified);
        let after = oauth::credential_fingerprint(&now);
        match (before, after) {
            (Some(b), Some(a)) if a != b => Err(Error::Config(
                "The stored credential rotated while it was being verified. Nothing was \
                 changed. Registering the pre-rotation generation would hand the slot a \
                 credential the server has already retired. Re-run when no refresh is in \
                 flight."
                    .into(),
            )),
            _ => Ok(()),
        }
    }

    /// Guard for `add_account`: the stored token must be THIS account's.
    ///
    /// `add_account` reads the IDENTITY from `.claude.json`'s `oauthAccount`
    /// and the CREDENTIAL from the Keychain or file store, two sources that
    /// nothing made agree. Measured in the field: an ssh session had
    /// `.claude.json` renamed to a new profile while the live Keychain item
    /// still held the original account's credential, so the slot was
    /// labelled one account and contained another, every later switch logged
    /// the wrong user in, and nothing surfaced the disagreement.
    ///
    /// The profile oracle answers "whose token is this". Compared uuid-first,
    /// like [`Switcher::resolved_matches_slot_identity`]: the email decides
    /// only when the slot carries no uuid. The org is corroborated either
    /// way: a uuid match under a disagreeing org is another account.
    ///
    /// An expired access token is unresolvable here, not refreshed. Spending
    /// the grant is a coordinated transition everywhere else (under the
    /// account lock and Claude Code's credential locks, the successor
    /// persisted to both stores), because an accepted rotation retires its
    /// predecessor server-side; a bare refresh here would strand the active
    /// store on the spent generation.
    ///
    /// Advisory in the oracle's usual direction: an unresolved lookup
    /// (offline, 401, schema drift) never blocks; only a resolved identity
    /// that disagrees refuses. An absent `organizationUuid` is unverifiable
    /// only about the org, and only once the email or uuid already matched.
    /// Returns the credential to register.
    pub fn reject_foreign_credential_capture(
        &self,
        creds: &str,
        email: &str,
        org_uuid: &str,
        account_uuid: &str,
    ) -> Result<String> {
        // Fail-open, but never silently: registering with the ownership
        // question unanswered is the state the field incident was in.
        let unverified = |why: &str| {
            self.console.line(&format!(
                "{} could not verify that the stored credential belongs to {email} ({why}). \
                 Registering anyway; re-run where the check can complete to confirm.",
                self.console.printer.accent("Notice:")
            ));
            Ok(creds.to_owned())
        };

        let oauth_data = oauth::extract_oauth_data(creds);
        if let Some(data) = &oauth_data
            && !data.get("accessToken").is_some_and(oauth::truthy)
            && !data.get("refreshToken").is_some_and(oauth::truthy)
        {
            // Claude Code empties both tokens in place after `invalid_grant`:
            // provably unusable, and registering it would overwrite a working
            // backup (the switch path's "wiped" classification).
            return Err(Error::Config(format!(
                "The stored credential for {email} has no access or refresh token (Claude \
                 Code clears both after a rejected refresh). Nothing was changed. Log in as \
                 {email} again, then re-run."
            )));
        }
        let Some(token) = oauth::extract_access_token(creds).filter(|t| !t.is_empty()) else {
            return unverified("no access token to resolve");
        };
        if let Some(data) = &oauth_data
            && oauth::is_oauth_token_expired(data.get("expiresAt"), self.env.clock.now())
        {
            return unverified("the access token is expired");
        }
        let Some(profile) = self.fetch_oauth_profile(&token) else {
            return unverified("the identity lookup did not resolve");
        };
        let seen_uuid = profile.uuid.trim();
        if !account_uuid.is_empty() {
            // A match falls through to the org corroboration below: returning
            // here would accept a uuid match under a disagreeing org. Stricter
            // than the sibling when one side's org is absent, deliberately: a
            // capture is a one-time write, not a per-switch check.
            if seen_uuid != account_uuid {
                return Err(Error::Config(format!(
                    "The stored credential does not belong to {email}: the token resolves to \
                     account {seen_uuid}, not {account_uuid}. Nothing was changed. This \
                     happens when the config names one account while the credential store \
                     still holds another's token (e.g. a renamed .claude.json over a live \
                     keychain item). Log in as {email} in THIS environment, then re-run."
                )));
            }
        } else {
            let seen = profile.email.as_deref().unwrap_or_default().trim();
            if seen.is_empty() {
                return unverified("the resolved identity carries no address");
            }
            if seen.to_lowercase() != email.to_lowercase() {
                return Err(Error::Config(format!(
                    "The stored credential does not belong to {email}: the token resolves to \
                     {seen}. Nothing was changed. This happens when the config names one \
                     account while the credential store still holds another's token (e.g. a \
                     renamed .claude.json over a live keychain item). Log in as {email} in \
                     THIS environment, then re-run."
                )));
            }
        }
        let Some(resolved_org) = profile.organization_uuid.as_deref() else {
            return Ok(creds.to_owned()); // structurally absent: unverifiable
        };
        let seen_org = resolved_org.trim();
        if seen_org == org_uuid {
            return Ok(creds.to_owned());
        }
        // Same address, different org: name the two organizations that
        // disagree. Either side can be the stale one, and a new login
        // repairs either: Claude Code 2.1.332 stores `oauthAccount` from the
        // new token's profile on sign-in, then saves the token.
        let label = |org: &str| {
            if org.is_empty() {
                "your personal account".to_owned()
            } else {
                format!("organization {org}")
            }
        };
        Err(Error::Config(format!(
            "The stored credential for {email} belongs to {}, but the config names {}. \
             Nothing was changed. Two accounts can share an email across organizations, and \
             either the credential or the config is out of date. Log in again in THIS \
             environment to the account you want to add, then re-run.",
            label(seen_org),
            label(org_uuid)
        )))
    }

    /// Guard for `add_account`: never capture a live managed key as OAuth.
    ///
    /// `add_account` snapshots the live credential under an `oauthAccount`
    /// identity, and the active read can return a raw `sk-ant-…` key: backed
    /// up as a kindless account it would corrupt the session guard, export
    /// and collision logic that key off `kind`.
    pub fn reject_live_api_key_capture(&self, creds: &str) -> Result<()> {
        if looks_like_api_key(Some(creds)) {
            return Err(Error::Validation(
                "Active login is an API-key account. Add it with 'cswap add-token \
                 sk-ant-...' instead of 'cswap add'."
                    .into(),
            ));
        }
        Ok(())
    }

    /// Refuse a token whose (email, personal org) already exists as the
    /// OTHER kind.
    ///
    /// Identity is (email, organizationUuid) only, so an OAuth slot and an
    /// API-key slot sharing an email could not be told apart at switch time.
    /// Rather than thread `kind` through the identity system, the collision
    /// is refused. The default `…@token.local` labels never collide; this
    /// only guards a forced `--email`.
    pub fn reject_cross_kind_collision(&self, email: &str, is_api_key: bool) -> Result<()> {
        let Some(data) = self.get_sequence_data()?.filter(|d| !d.is_empty()) else {
            return Ok(());
        };
        let Some(slot) = Self::find_account_slot(&data, email, "") else {
            return Ok(());
        };
        let existing = self.account_kind(Some(&slot))?;
        let new = if is_api_key { "api_key" } else { "oauth" };
        if existing != new {
            let label = |kind: &str| {
                if kind == "api_key" {
                    "API-key"
                } else {
                    "OAuth"
                }
            };
            return Err(Error::Validation(format!(
                "'{email}' already exists as an {} account (slot {slot}); cannot add it as an \
                 {} account. Pass a distinct --email.",
                label(existing),
                label(new)
            )));
        }
        Ok(())
    }
}
