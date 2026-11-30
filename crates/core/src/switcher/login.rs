//! `cswap login`: sign in through Claude Code in a scratch profile and store
//! the login. Ports `login_account`, `_store_sign_in` and
//! `_OTHER_ACCOUNT_HINT`. The sign-in itself is [`crate::signin`].

use serde_json::{Map, Value};

use super::add::sequence_insert;
use super::roster::{SequenceData, record_of, str_field, touch};
use super::{Switcher, TOKEN_PLACEHOLDER_DOMAIN, not_yet_ported};
use crate::claude_locks::{self, claude_config_lock, claude_credentials_lock};
use crate::models::{get_timestamp, normalize_alias};
use crate::signin::{SignIn, SignInOptions};
use crate::usage_store::Identities;
use crate::{Error, Result};

/// Printed whenever a sign-in came back as an account other than the one
/// wanted.
pub const OTHER_ACCOUNT_HINT: &str = "A browser signs in the claude.ai account it already holds. \
     To choose another, open the sign-in link in a private window or a different browser profile.";

/// Where a completed sign-in went ([`Switcher::store_sign_in`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInOutcome {
    /// Stored in a new slot.
    Added,
    /// Replaced the login of the account's slot.
    Updated,
    /// The account's healthy stored login was left alone.
    Kept,
    /// The account is the one Claude Code is using and has no slot.
    Unmanaged,
}

/// What `cswap login` does.
#[derive(Debug, Clone, Default)]
pub struct LoginRequest<'a> {
    /// NUM|EMAIL|ALIAS of a stored account to sign in again.
    pub identifier: Option<&'a str>,
    /// Address to pre-fill on the sign-in page.
    pub email: Option<&'a str>,
    /// Ask Claude Code for an SSO sign-in.
    pub sso: bool,
    /// Short display alias to set on the stored account.
    pub alias: Option<&'a str>,
    /// Let Claude Code open the link in the default browser, which signs in
    /// the account that browser already holds.
    pub open_browser: bool,
}

impl Switcher {
    /// Sign in to an account through Claude Code and store the login.
    ///
    /// The sign-in runs in a scratch profile, so it does not touch the login
    /// Claude Code is using. The slot follows from the account that came
    /// back:
    ///
    /// - An account with no slot gets the next one. It is stored, not
    ///   activated.
    /// - An account that has a slot keeps its stored login, unless that login
    ///   is marked dead or the slot was named with `identifier`; then the new
    ///   login replaces it. A healthy login is left alone because the usual
    ///   cause is the browser signing in an account it already held.
    /// - With `identifier` the account that came back must be the one that
    ///   slot held when the command started, and still hold it. With `email`
    ///   it must have that address. Otherwise nothing is stored.
    /// - The account Claude Code is using, when it has no slot, is left to
    ///   `cswap add`, which stores the login Claude Code holds.
    ///
    /// When the replaced login is the one Claude Code is using, the live
    /// login is rewritten from the slot (`activate_stored_login`) before the
    /// locks are released: a switch backs the live login up into its slot,
    /// so one that found the slot newer than the live store would replace
    /// the new login with the old one.
    ///
    /// The ownership check runs before the locks are taken; under them there
    /// is only local I/O.
    pub fn login_account(&self, req: &LoginRequest<'_>) -> Result<()> {
        self.refuse_session_shell()?;
        self.setup_directories()?;
        self.init_sequence_file()?;
        self.migrate_org_fields()?;
        let alias = req
            .alias
            .map(|a| normalize_alias(a).map_err(|e| Error::Validation(e.0)))
            .transpose()?;
        let p = &self.console.printer;

        let mut target: Option<String> = None;
        let (mut target_org, mut target_tag) = (String::new(), String::new());
        let mut hint = req.email.map(str::to_owned);
        if let Some(identifier) = req.identifier {
            if req.email.is_some() {
                return Err(Error::Validation(
                    "--email cannot be combined with an account: the account's stored address \
                     is used"
                        .into(),
                ));
            }
            let (num, email, org) = self.resolve_account(identifier)?;
            let data = self.get_sequence_data()?.unwrap_or_default();
            target_tag = Self::display_tag(
                record_of(&data, &num)
                    .map(|r| str_field(r, "organizationName"))
                    .unwrap_or_default(),
            )
            .to_owned();
            if self.account_kind(Some(&num))? == "api_key" {
                return Err(Error::Validation(format!(
                    "Account {num} is an API key, which has no sign-in. Replace the key with: \
                     cswap add-token --slot {num}"
                )));
            }
            if email.ends_with(TOKEN_PLACEHOLDER_DOMAIN) {
                return Err(Error::Validation(format!(
                    "Account {num} was added from a token and records no account to sign in \
                     as. Add the account itself with: cswap login"
                )));
            }
            target = Some(num);
            hint = Some(email);
            target_org = org;
        } else if let Some(email) = req.email
            && !self.validate_email(email)
        {
            return Err(Error::Validation(format!("Invalid email format: {email}")));
        }

        if !req.open_browser {
            let wanted = match &target {
                Some(_) => hint.clone().unwrap_or_default(),
                None => "the account to add".into(),
            };
            self.console.line(&format!(
                "Open the link below in a browser window where you can sign in as {wanted}, \
                 then paste the code it shows here."
            ));
            self.console.line(&p.dimmed(
                "A window already signed in to claude.ai uses that account without asking. Use \
                 a private window for a different one.",
            ));
        }
        let Some(result) = self.run_signin(&SignInOptions {
            email: hint.clone(),
            sso: req.sso,
            open_browser: req.open_browser,
        })?
        else {
            self.console
                .line(&p.dimmed("Sign-in cancelled. Nothing was changed."));
            return Ok(());
        };

        let tag = Self::display_tag(&result.organization_name);
        let who = format!("{} {}", result.email, p.muted(&format!("[{tag}]")));
        if let Some(email) = req.email
            && result.email.to_lowercase() != email.to_lowercase()
        {
            return Err(Error::SignIn(format!(
                "You signed in as {} [{tag}], not {email}. Nothing was changed. \
                 {OTHER_ACCOUNT_HINT}",
                result.email
            )));
        }
        let identity = (result.email.clone(), result.organization_uuid.clone());
        if let Some(t) = &target
            && (Some(&identity.0) != hint.as_ref() || identity.1 != target_org)
        {
            return Err(Error::SignIn(format!(
                "You signed in as {} [{tag}], but Account {t} is {} [{target_tag}]. Nothing \
                 was changed. {OTHER_ACCOUNT_HINT}",
                result.email,
                hint.as_deref().unwrap_or_default()
            )));
        }
        let credentials = self.reject_foreign_credential_capture(
            &result.credentials,
            &result.email,
            &result.organization_uuid,
            &result.account_uuid,
        )?;

        let mut activation_error: Option<Error> = None;
        let mut activation_warnings: Vec<String> = Vec::new();
        let (outcome, account_num, is_live) = {
            let _account = self.account_lock()?;
            let _credentials = claude_credentials_lock(&self.env, claude_locks::DEFAULT_TIMEOUT)?;
            let _config = claude_config_lock(&self.env, claude_locks::DEFAULT_TIMEOUT)?;
            let stored =
                self.store_sign_in(&result, &credentials, target.as_deref(), alias.as_deref())?;
            if let (SignInOutcome::Updated, Some(num), true) = (stored.0, &stored.1, stored.2) {
                let data = self.get_sequence_data()?.unwrap_or_default();
                if let Err(e) =
                    self.activate_stored_login(&data, num, &identity, &mut activation_warnings)
                {
                    // A failed write included: the slot holds the new login
                    // either way, and the message below says how to finish.
                    activation_error = Some(e);
                }
            }
            stored
        };
        let account_num = account_num.unwrap_or_default();

        match outcome {
            SignInOutcome::Unmanaged => {
                self.console.line(&format!(
                    "{who} is the account Claude Code is signed in as now. Nothing was changed. \
                     Save it with: cswap add"
                ));
                self.console.line(&p.dimmed(OTHER_ACCOUNT_HINT));
                return Ok(());
            }
            SignInOutcome::Kept => {
                self.console.line(&format!(
                    "{} as Account {account_num} ({who}). Its stored login was left as it is.",
                    p.accent("Already saved")
                ));
                self.console.line(&p.dimmed(OTHER_ACCOUNT_HINT));
                self.console.line(&p.dimmed(&format!(
                    "To sign Account {account_num} in again: cswap login {account_num}"
                )));
                return Ok(());
            }
            SignInOutcome::Added | SignInOutcome::Updated => {}
        }

        let ids: Identities = [(account_num.clone(), identity.clone())].into();
        self.usage_store
            .clear_dead_token(&[account_num.as_str()], &ids, None)?;
        if outcome == SignInOutcome::Added {
            log::info!(
                "Added account {account_num} by sign-in: {} (org: {})",
                result.email,
                if result.organization_uuid.is_empty() {
                    "personal"
                } else {
                    &result.organization_uuid
                }
            );
            self.console.line(&format!(
                "{} Account {account_num}: {who}",
                p.accent("Added")
            ));
            let state = match self.get_current_account() {
                Some((email, _)) => format!("Claude Code is still signed in as {email}."),
                None => "Claude Code is not signed in.".into(),
            };
            self.console.line(&p.dimmed(&format!(
                "{state} To use this account: cswap switch {account_num}"
            )));
            return Ok(());
        }

        log::info!(
            "Updated credentials for account {account_num} by sign-in: {}",
            result.email
        );
        if let Some(e) = activation_error {
            return Err(Error::Switch(format!(
                "Account {account_num}'s stored login was updated, but the login Claude Code is \
                 using was not rewritten: {e} Once that is resolved, run: cswap switch \
                 {account_num} --force"
            )));
        }
        for message in &activation_warnings {
            self.console.warning(message);
        }
        self.console.line(&format!(
            "{} for Account {account_num} ({who}).",
            p.accent("Updated credentials")
        ));
        if is_live {
            self.console
                .line(&p.dimmed("Claude Code now uses the new login."));
        }
        Ok(())
    }

    /// Decide where a completed sign-in belongs and store it there.
    ///
    /// The caller holds the locks a switch takes. The roster, the live
    /// identity and the dead-login mark are read under them, so a slot
    /// removed, moved or repaired and a switch made while the browser was
    /// open are seen as they are now. `target` is the slot named on the
    /// command line, already checked against the sign-in as that slot was
    /// when the command started.
    ///
    /// A slot is the account's when the address and the organization match,
    /// and so is the live login. When both sides also carry an account id the
    /// ids must agree: an address can pass to a new account, and a switch's
    /// backup treats that one as a different account, so its login belongs
    /// neither in the slot nor over that live login. A slot without an id
    /// gets the one that came back.
    ///
    /// An existing slot's credential is its last write: a write that fails
    /// before it leaves the slot with the login it had, and nothing can fail
    /// between it and the live rewrite that follows. A new slot is listed
    /// last, so no slot is listed without a login.
    ///
    /// Returns `(outcome, slot, is_live)`; `is_live` says whether the account
    /// is the one Claude Code is using.
    pub fn store_sign_in(
        &self,
        result: &SignIn,
        credentials: &str,
        target: Option<&str>,
        alias: Option<&str>,
    ) -> Result<(SignInOutcome, Option<String>, bool)> {
        let mut data = self.get_sequence_data()?.unwrap_or_default();
        let slot = Self::find_account_slot(&data, &result.email, &result.organization_uuid);
        let tag = Self::display_tag(&result.organization_name);
        if let Some(t) = target
            && slot.as_deref() != Some(t)
        {
            return Err(Error::SignIn(format!(
                "Account {t} was removed or moved while the sign-in was open. Nothing was \
                 changed."
            )));
        }
        let stored_uuid = slot
            .as_deref()
            .and_then(|s| record_of(&data, s))
            .and_then(|r| r.get("uuid"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if !stored_uuid.is_empty()
            && !result.account_uuid.is_empty()
            && stored_uuid != result.account_uuid
        {
            let s = slot.as_deref().unwrap_or_default();
            return Err(Error::SignIn(format!(
                "You signed in as {} [{tag}], but Account {s} stores a different account under \
                 the same address and organization (the account ids differ). Nothing was \
                 changed. If that account no longer exists, run: cswap remove {s}, then cswap \
                 login",
                result.email
            )));
        }
        let is_live = self
            .get_current_identity_triple()
            .is_some_and(|(email, org, uuid)| {
                email == result.email
                    && org == result.organization_uuid
                    && (uuid.is_empty()
                        || result.account_uuid.is_empty()
                        || uuid == result.account_uuid)
            });
        let Some(existing) = slot.clone() else {
            if is_live {
                return Ok((SignInOutcome::Unmanaged, None, true));
            }
            return self.store_new_sign_in(&mut data, result, credentials, alias, is_live);
        };
        if target.is_none() && !self.slot_token_dead(&existing, &result.email)? {
            return Ok((SignInOutcome::Kept, Some(existing), is_live));
        }
        self.check_alias(alias, &existing)?;
        self.write_account_config(&existing, &result.email, &result.config)?;
        if let Some(record) = record_mut_any(&mut data, &existing) {
            if stored_uuid.is_empty() && !result.account_uuid.is_empty() {
                record.insert("uuid".into(), Value::String(result.account_uuid.clone()));
            }
            if let Some(alias) = alias {
                record.insert("alias".into(), Value::String(alias.to_owned()));
            }
        }
        touch(self, &mut data);
        self.write_json(&self.sequence_file, &data)?;
        self.write_account_credentials(&existing, &result.email, credentials)?;
        Ok((SignInOutcome::Updated, Some(existing), is_live))
    }

    fn check_alias(&self, alias: Option<&str>, account_num: &str) -> Result<()> {
        if let Some(alias) = alias
            && let Some(other) = self.alias_in_use(alias, Some(account_num))?
        {
            return Err(Error::Validation(format!(
                "Alias '{alias}' is already used by account {other}"
            )));
        }
        Ok(())
    }

    fn store_new_sign_in(
        &self,
        data: &mut SequenceData,
        result: &SignIn,
        credentials: &str,
        alias: Option<&str>,
        is_live: bool,
    ) -> Result<(SignInOutcome, Option<String>, bool)> {
        let account_num = self.get_next_account_number()?.to_string();
        self.check_alias(alias, &account_num)?;
        self.write_account_config(&account_num, &result.email, &result.config)?;
        self.write_account_credentials(&account_num, &result.email, credentials)?;
        let mut record = Map::new();
        record.insert("email".into(), Value::String(result.email.clone()));
        record.insert("uuid".into(), Value::String(result.account_uuid.clone()));
        record.insert(
            "organizationUuid".into(),
            Value::String(result.organization_uuid.clone()),
        );
        record.insert(
            "organizationName".into(),
            Value::String(result.organization_name.clone()),
        );
        record.insert("added".into(), Value::String(get_timestamp(&self.env)));
        if let Some(alias) = alias {
            record.insert("alias".into(), Value::String(alias.to_owned()));
        }
        let accounts = data
            .entry("accounts")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(accounts) = accounts.as_object_mut() {
            accounts.insert(account_num.clone(), Value::Object(record));
        }
        sequence_insert(data, account_num.parse().unwrap_or_default());
        touch(self, data);
        self.write_json(&self.sequence_file, data)?;
        Ok((SignInOutcome::Added, Some(account_num), is_live))
    }

    /// Rewrite the live login from a slot's stored one (Python's
    /// `_activate_stored_login` with `force_activate=True,
    /// emit_output=False`). **Not yet ported** (slice 4, with `switch`).
    pub fn activate_stored_login(
        &self,
        _data: &SequenceData,
        _account_num: &str,
        _identity: &(String, String),
        _warnings_out: &mut Vec<String>,
    ) -> Result<()> {
        Err(not_yet_ported("_activate_stored_login"))
    }
}

/// A slot's record, mutably, even when empty.
fn record_mut_any<'a>(data: &'a mut SequenceData, num: &str) -> Option<&'a mut Map<String, Value>> {
    data.get_mut("accounts")?
        .as_object_mut()?
        .get_mut(num)?
        .as_object_mut()
}
