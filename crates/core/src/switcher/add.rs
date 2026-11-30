//! Adding and removing managed accounts: `add_account` (the login Claude Code
//! holds now), `add_account_from_token` (a setup-token or API key) and
//! `remove_account`.
//!
//! Prompts read the console's input ([`super::Console::prompt`]). End of input
//! at a confirmation reads as "no" (Python lets `EOFError` escape from
//! `remove_account`'s prompts; here nothing is removed either way).

use serde_json::{Map, Value, json};

use super::roster::{SequenceData, accounts_of, is_digits, record_of, str_field, touch};
use super::{SETUP_TOKEN_SCOPES, Switcher, TOKEN_PLACEHOLDER_DOMAIN};
use crate::credentials::looks_like_api_key;
use crate::models::{get_timestamp, normalize_alias};
use crate::usage_store::Identities;
use crate::{Error, Result, pyjson};

/// Remove the first `n` from `sequence` (`list.remove`, absent tolerated).
pub(crate) fn sequence_remove(data: &mut SequenceData, n: i64) {
    if let Some(seq) = data.get_mut("sequence").and_then(Value::as_array_mut)
        && let Some(i) = seq.iter().position(|v| v.as_i64() == Some(n))
    {
        seq.remove(i);
    }
}

/// Append `n` to `sequence` unless present, keeping it sorted.
pub(crate) fn sequence_insert(data: &mut SequenceData, n: i64) {
    let seq = data
        .entry("sequence")
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(seq) = seq.as_array_mut()
        && !seq.iter().any(|v| v.as_i64() == Some(n))
    {
        seq.push(Value::from(n));
        seq.sort_by_key(|v| v.as_i64().unwrap_or(i64::MAX));
    }
}

fn accounts_mut(data: &mut SequenceData) -> &mut Map<String, Value> {
    let accounts = data
        .entry("accounts")
        .or_insert_with(|| Value::Object(Map::new()));
    if !accounts.is_object() {
        *accounts = Value::Object(Map::new());
    }
    accounts.as_object_mut().expect("accounts is an object")
}

/// Where an add with an explicit `--slot` puts the account, decided before
/// anything is destroyed.
struct SlotPlan {
    account_num: String,
    /// The slot's current occupant, a different account: `(num, email, org)`.
    displace: Option<(String, String, String)>,
    /// The same account's old slot, when it moves.
    migrate_from: Option<String>,
    /// The user's settings carried onto the rebuilt record.
    carried: Map<String, Value>,
}

/// An `(email, org)` pair: the identity a slot holds.
fn holds(record: &Map<String, Value>, email: &str, org: &str) -> bool {
    record.get("email").and_then(Value::as_str) == Some(email)
        && record
            .get("organizationUuid")
            .map_or(Some(""), Value::as_str)
            == Some(org)
}

impl Switcher {
    /// Plan an add into `slot` for `(email, org)`; `None` when the person
    /// declined to overwrite an occupied slot.
    fn plan_slot(
        &self,
        slot: i64,
        email: &str,
        org: &str,
        assume_yes: bool,
    ) -> Result<Option<SlotPlan>> {
        if slot < 1 {
            return Err(Error::Config("Slot number must be >= 1".into()));
        }
        let account_num = slot.to_string();
        let data = self.get_sequence_data()?.unwrap_or_default();
        let migrate_from = Self::find_account_slot(&data, email, org).filter(|n| *n != account_num);
        let mut displace = None;
        if let Some(existing) = accounts_of(&data)
            .and_then(|a| a.get(&account_num))
            .and_then(Value::as_object)
        {
            let existing_email = existing
                .get("email")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            if !holds(existing, email, org) {
                let p = &self.console.printer;
                let tag = Self::display_tag(str_field(existing, "organizationName"));
                self.console
                    .warning(&format!("Slot {slot} already occupied"));
                self.console.line(&format!(
                    "{existing_email} {}",
                    p.muted(&format!("[{tag}]"))
                ));
                if !assume_yes {
                    let answer = self
                        .console
                        .prompt(&format!("Overwrite slot {slot}? [y/N] "));
                    let Some(answer) = answer else {
                        self.console.line(&format!("\n{}", p.dimmed("Cancelled")));
                        return Ok(None);
                    };
                    let answer = answer.trim().to_lowercase();
                    if answer != "y" && answer != "yes" {
                        self.console.line(&p.dimmed("Cancelled"));
                        return Ok(None);
                    }
                }
                displace = Some((
                    account_num.clone(),
                    existing_email.to_owned(),
                    str_field(existing, "organizationUuid").to_owned(),
                ));
            }
        }
        // The settings the user put on the slot belong to the account, not
        // to the login being refreshed: losing them would silently return a
        // parked account to rotation or drop it onto the global policy. Only
        // a record of the SAME account is read; a displaced occupant's
        // lineage ends with it.
        let mut carried = Map::new();
        if let Some(prior) = record_of(&data, &account_num)
            && holds(prior, email, org)
        {
            carried = Self::carried_settings(Some(prior));
        }
        if let Some(from) = &migrate_from {
            carried.extend(Self::carried_settings(record_of(&data, from)));
        }
        Ok(Some(SlotPlan {
            account_num,
            displace,
            migrate_from,
            carried,
        }))
    }

    /// Clear the slots a plan displaces or vacates (files, roster, and for a
    /// displaced account its directory mappings).
    fn clear_planned_slots(&self, plan: &SlotPlan) -> Result<()> {
        if let Some((d_num, d_email, d_org)) = &plan.displace {
            self.delete_account_files(d_num, d_email)?;
            let mut data = self.get_sequence_data()?.unwrap_or_default();
            sequence_remove(&mut data, d_num.parse().unwrap_or_default());
            accounts_mut(&mut data).remove(d_num);
            self.write_json(&self.sequence_file, &data)?;
            self.prune_mappings(d_email, d_org)?;
        }
        if let Some(from) = &plan.migrate_from {
            let mut data = self.get_sequence_data()?.unwrap_or_default();
            let old_email = record_of(&data, from)
                .map(|r| str_field(r, "email").to_owned())
                .unwrap_or_default();
            self.delete_account_files(from, &old_email)?;
            sequence_remove(&mut data, from.parse().unwrap_or_default());
            accounts_mut(&mut data).remove(from);
            self.write_json(&self.sequence_file, &data)?;
        }
        Ok(())
    }

    /// A refreshed credential lifts any dead-token quarantine on the slot.
    fn clear_slot_strike(&self, account_num: &str, email: &str, org: &str) -> Result<()> {
        let ids: Identities = [(account_num.to_owned(), (email.to_owned(), org.to_owned()))].into();
        self.usage_store
            .clear_dead_token(&[account_num], &ids, None)
            .map(|_| ())
    }

    fn check_alias_free(&self, alias: Option<&str>, account_num: Option<&str>) -> Result<()> {
        if let Some(alias) = alias
            && let Some(other) = self.alias_in_use(alias, account_num)?
        {
            return Err(Error::Validation(format!(
                "Alias '{alias}' is already used by account {other}"
            )));
        }
        Ok(())
    }

    /// The live credential to register, past every capture guard.
    fn capture_live(&self, identity: &(String, String, String)) -> Result<String> {
        let creds = match self.read_capture_credentials()? {
            None => {
                return Err(Error::CredentialRead(
                    "Failed to read credentials for current account".into(),
                ));
            }
            Some(c) if c.is_empty() => {
                return Err(Error::CredentialRead(
                    "No credentials found for current account".into(),
                ));
            }
            Some(c) => c,
        };
        self.reject_live_api_key_capture(&creds)?;
        let (email, org, uuid) = identity;
        let creds = self.reject_foreign_credential_capture(&creds, email, org, uuid)?;
        self.reject_credential_drift_since_verify(&creds)?;
        Ok(creds)
    }

    /// `~/.claude.json`'s text.
    fn read_live_config_text(&self) -> Result<String> {
        match std::fs::read_to_string(self.claude_config_path()) {
            Ok(text) => Ok(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(Error::Config("Claude config file not found".into()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Err(Error::Config(
                "Permission denied reading Claude config".into(),
            )),
            Err(e) => Err(e.into()),
        }
    }

    /// Add the login Claude Code holds now to the managed accounts.
    ///
    /// `slot`: where to store it; `None` picks the next free number. An
    /// occupied slot holding a different account asks before it is
    /// overwritten (`assume_yes` skips the question, for callers that
    /// confirmed already). Re-adding the account that holds the slot, or
    /// moving it there from another, refreshes the login and keeps the
    /// settings the user put on it (alias, disabled, fallback, threshold,
    /// priority). `alias`: set on the account; when omitted an existing alias
    /// is kept.
    pub fn add_account(
        &self,
        slot: Option<i64>,
        assume_yes: bool,
        alias: Option<&str>,
    ) -> Result<()> {
        self.refuse_session_shell()?;
        self.setup_directories()?;
        self.init_sequence_file()?;
        self.migrate_org_fields()?;
        let alias = alias
            .map(|a| normalize_alias(a).map_err(|e| Error::Validation(e.0)))
            .transpose()?;
        let alias = alias.as_deref();
        let p = &self.console.printer;

        let Some(identity) = self.get_current_identity_triple() else {
            return Err(Error::Config(
                "No active Claude account found. Please log in first.".into(),
            ));
        };
        let (current_email, current_org) = (identity.0.clone(), identity.1.clone());

        // No slot named and the account exists: refresh it in place.
        if slot.is_none() && self.account_exists(&current_email, &current_org)? {
            let mut seq = self.get_sequence_data()?.unwrap_or_default();
            let account_num =
                Self::find_account_slot(&seq, &current_email, &current_org).unwrap_or_default();
            let org_name = record_of(&seq, &account_num)
                .map(|r| str_field(r, "organizationName").to_owned())
                .unwrap_or_default();
            self.check_alias_free(alias, Some(&account_num))?;
            let creds = self.capture_live(&identity)?;
            let config = self.read_live_config_text()?;
            // AFTER the read, because it licenses those bytes, and against the
            // triple that was read (a rebuild from the unpacked names could
            // mix two accounts and never match).
            self.reject_identity_drift_since_verify(&identity)?;
            self.write_account_credentials(&account_num, &current_email, &creds)?;
            self.write_account_config(&account_num, &current_email, &config)?;
            self.clear_slot_strike(&account_num, &current_email, &current_org)?;
            if let Some(alias) = alias
                && let Some(record) = accounts_mut(&mut seq)
                    .get_mut(&account_num)
                    .and_then(Value::as_object_mut)
            {
                record.insert("alias".into(), Value::String(alias.to_owned()));
            }
            seq.insert(
                "activeAccountNumber".into(),
                Value::from(account_num.parse::<i64>().unwrap_or_default()),
            );
            touch(self, &mut seq);
            self.write_json(&self.sequence_file, &seq)?;
            let tag = Self::display_tag(&org_name);
            log::info!("Updated credentials for account {account_num}: {current_email}");
            self.console.line(&format!(
                "{} for Account {account_num} ({current_email} {}).",
                p.accent("Updated credentials"),
                p.muted(&format!("[{tag}]"))
            ));
            self.console
                .line(&p.dimmed("To add a different account, run: cswap login"));
            return Ok(());
        }

        // Decide the slot and collect confirmations; nothing destructive
        // until the new account's credential is read.
        let plan = match slot {
            Some(slot) => match self.plan_slot(slot, &current_email, &current_org, assume_yes)? {
                Some(plan) => plan,
                None => return Ok(()),
            },
            None => SlotPlan {
                account_num: self.get_next_account_number()?.to_string(),
                displace: None,
                migrate_from: None,
                carried: Map::new(),
            },
        };
        let account_num = plan.account_num.clone();
        self.check_alias_free(alias, Some(&account_num))?;

        let creds = self.capture_live(&identity)?;
        let config = self.read_live_config_text()?;
        // Read strictly: the ownership probe's round trip sits between the
        // identity read the add was verified against and this one, and a
        // `.claude.json` caught mid-rewrite must not blank the slot's uuid
        // and org fields. `None` now means only that the file was deleted in
        // that window.
        let Some(config_data) = self.read_json_strict(&self.claude_config_path())? else {
            return Err(Error::Config("Claude config file not found".into()));
        };
        let empty = Map::new();
        let oauth_account = config_data
            .get("oauthAccount")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let account_uuid = str_field(oauth_account, "accountUuid").to_owned();
        let organization_uuid = str_field(oauth_account, "organizationUuid").to_owned();
        let organization_name = str_field(oauth_account, "organizationName").to_owned();

        self.reject_identity_drift_since_verify(&identity)?;

        // The new account's data is in memory: now clean up.
        self.clear_planned_slots(&plan)?;

        self.write_account_credentials(&account_num, &current_email, &creds)?;
        self.write_account_config(&account_num, &current_email, &config)?;
        self.clear_slot_strike(&account_num, &current_email, &organization_uuid)?;

        let mut data = self.get_sequence_data()?.unwrap_or_default();
        let mut record = json!({
            "email": current_email,
            "uuid": account_uuid,
            "organizationUuid": organization_uuid,
            "organizationName": organization_name,
            "added": get_timestamp(&self.env),
        })
        .as_object()
        .cloned()
        .unwrap_or_default();
        let mut carried = plan.carried.clone();
        if let Some(alias) = alias {
            // An explicit --alias wins over the carried one.
            carried.insert("alias".into(), Value::String(alias.to_owned()));
        }
        record.extend(carried);
        accounts_mut(&mut data).insert(account_num.clone(), Value::Object(record));
        let n: i64 = account_num.parse().unwrap_or_default();
        sequence_insert(&mut data, n);
        data.insert("activeAccountNumber".into(), Value::from(n));
        touch(self, &mut data);
        self.write_json(&self.sequence_file, &data)?;

        let tag = Self::display_tag(&organization_name);
        log::info!(
            "Added account {account_num}: {current_email} (org: {})",
            if organization_uuid.is_empty() {
                "personal"
            } else {
                &organization_uuid
            }
        );
        if let (Some(from), Some(slot)) = (&plan.migrate_from, slot) {
            self.console
                .line(&p.dimmed(&format!("Moved from slot {from} → {slot}")));
        }
        self.console.line(&format!(
            "{} Account {account_num}: {current_email} {}",
            p.accent("Added"),
            p.muted(&format!("[{tag}]"))
        ));
        Ok(())
    }

    /// Register a raw OAuth setup-token or managed API key as an account.
    ///
    /// For headless servers, or a token received from another machine, with
    /// no Claude Code login here. The kind is detected: a bare `sk-ant-…`
    /// value of any Console key family is a managed API key (stored raw,
    /// activated on Claude Code's API-key auth axis); an `sk-ant-oat…` token,
    /// or anything else, is an OAuth setup-token. No Anthropic API call is
    /// made.
    ///
    /// `token`: the value, `"-"` to read one line from the console's input,
    /// or `""` to prompt for it without echo. `email`: defaults to
    /// `setup-token-<slot>@token.local` (`api-key-<slot>@…` for a key), since
    /// these tokens carry no email. `slot`: auto-assigned when `None`;
    /// re-adding to the slot the account holds refreshes the token and keeps
    /// its settings. `assume_yes` skips the occupied-slot question.
    pub fn add_account_from_token(
        &self,
        token: &str,
        email: Option<&str>,
        slot: Option<i64>,
        assume_yes: bool,
    ) -> Result<()> {
        self.refuse_session_shell()?;
        let token = match token {
            "-" => self.console.read_line(),
            "" => self.console.secret("Token: "),
            t => t.to_owned(),
        };
        let token = token.trim();
        if token.is_empty() {
            return Err(Error::Validation("Token cannot be empty".into()));
        }
        let is_api_key = looks_like_api_key(Some(token));
        if let Some(e) = email.filter(|e| !e.is_empty())
            && !self.validate_email(e)
        {
            return Err(Error::Validation(format!("Invalid email format: {e}")));
        }
        self.setup_directories()?;
        self.init_sequence_file()?;
        self.migrate_org_fields()?;

        // A placeholder email when none is given: the slot number gives every
        // default account a unique key.
        let mut slot = slot;
        let email = match email.filter(|e| !e.is_empty()) {
            Some(e) => e.to_owned(),
            None => {
                let n = match slot {
                    Some(n) => n,
                    None => {
                        let n = self.get_next_account_number()?;
                        slot = Some(n);
                        n
                    }
                };
                let label = if is_api_key { "api-key" } else { "setup-token" };
                format!("{label}-{n}{TOKEN_PLACEHOLDER_DOMAIN}")
            }
        };
        let email = email.as_str();
        // Identity is (email, org) only: an API-key and an OAuth account
        // sharing an email could not be told apart at switch time.
        self.reject_cross_kind_collision(email, is_api_key)?;

        let credentials = if is_api_key {
            token.to_owned()
        } else {
            pyjson::dumps(&json!({"claudeAiOauth": {
                "accessToken": token,
                "scopes": SETUP_TOKEN_SCOPES,
            }}))
        };
        let config = pyjson::dumps(&json!({"oauthAccount": {
            "emailAddress": email,
            "accountUuid": "",
            "organizationUuid": null,
            "organizationName": null,
        }}));
        let p = &self.console.printer;
        let kind_label = if is_api_key { "API key" } else { "token" };

        // The account exists (same email, personal): refresh in place.
        if slot.is_none() && self.account_exists(email, "")? {
            let mut seq = self.get_sequence_data()?.unwrap_or_default();
            let Some(account_num) = Self::find_account_slot(&seq, email, "") else {
                return Err(Error::Config(format!(
                    "Existing account metadata for {email} is inconsistent"
                )));
            };
            self.write_account_credentials(&account_num, email, &credentials)?;
            self.write_account_config(&account_num, email, &config)?;
            // Otherwise a stale strike keeps the account at "re-login
            // needed" and the new token is never fetched.
            self.clear_slot_strike(&account_num, email, "")?;
            touch(self, &mut seq);
            self.write_json(&self.sequence_file, &seq)?;
            log::info!("Updated {kind_label} for account {account_num}: {email}");
            self.console.line(&format!(
                "{} for Account {account_num} ({email} {}).",
                p.accent(&format!("Updated {kind_label}")),
                p.muted("[personal]")
            ));
            return Ok(());
        }

        let plan = match slot {
            Some(slot) => match self.plan_slot(slot, email, "", assume_yes)? {
                Some(plan) => plan,
                None => return Ok(()),
            },
            None => SlotPlan {
                account_num: self.get_next_account_number()?.to_string(),
                displace: None,
                migrate_from: None,
                carried: Map::new(),
            },
        };
        let account_num = plan.account_num.clone();
        self.clear_planned_slots(&plan)?;

        self.write_account_credentials(&account_num, email, &credentials)?;
        self.write_account_config(&account_num, email, &config)?;
        self.clear_slot_strike(&account_num, email, "")?;

        let mut data = self.get_sequence_data()?.unwrap_or_default();
        let mut record = json!({
            "email": email,
            "uuid": "",
            "organizationUuid": "",
            "organizationName": "",
            "added": get_timestamp(&self.env),
        })
        .as_object()
        .cloned()
        .unwrap_or_default();
        if is_api_key {
            record.insert("kind".into(), Value::String("api_key".into()));
        }
        record.extend(plan.carried.clone());
        accounts_mut(&mut data).insert(account_num.clone(), Value::Object(record));
        sequence_insert(&mut data, account_num.parse().unwrap_or_default());
        touch(self, &mut data);
        self.write_json(&self.sequence_file, &data)?;

        let source_label = if is_api_key { "API key" } else { "token" };
        log::info!("Added account {account_num} from {source_label}: {email}");
        if let (Some(from), Some(slot)) = (&plan.migrate_from, slot) {
            self.console
                .line(&p.dimmed(&format!("Moved from slot {from} → {slot}")));
        }
        self.console.line(&format!(
            "{} Account {account_num}: {email} {} {}",
            p.accent("Added"),
            p.muted("[personal]"),
            p.muted(&format!("(from {source_label})"))
        ));
        Ok(())
    }

    /// Remove an account from the managed accounts.
    ///
    /// `assume_yes` skips the confirmation (the TUI confirms before calling).
    /// An email matching several slots asks which one.
    pub fn remove_account(&self, identifier: &str, assume_yes: bool) -> Result<()> {
        self.refuse_session_shell()?;
        if !self.sequence_file.exists() {
            return Err(Error::Config("No accounts are managed yet".into()));
        }
        self.get_sequence_data_migrated()?;
        let p = &self.console.printer;
        let mut identifier = identifier.to_owned();

        if !is_digits(&identifier) {
            let is_alias = self.find_account_by_alias(&identifier)?.is_some();
            if !is_alias && !self.validate_email(&identifier) {
                return Err(Error::Validation(format!(
                    "Invalid account identifier: {identifier}"
                )));
            }
            // Aliases are unique by construction; an email may match several
            // slots (one per organization).
            if !is_alias {
                let data = self.get_sequence_data()?.unwrap_or_default();
                let matches: Vec<String> = accounts_of(&data)
                    .map(|a| {
                        a.iter()
                            .filter(|(_, acc)| {
                                acc.get("email").and_then(Value::as_str)
                                    == Some(identifier.as_str())
                            })
                            .map(|(n, _)| n.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                if matches.len() > 1 {
                    self.console
                        .line(&format!("Multiple accounts found for '{identifier}':"));
                    for num in &matches {
                        let org_name = record_of(&data, num)
                            .map(|r| str_field(r, "organizationName"))
                            .unwrap_or_default();
                        let tag = Self::display_tag(org_name);
                        self.console.line(&format!(
                            "  {num}: {identifier} {}",
                            p.muted(&format!("[{tag}]"))
                        ));
                    }
                    let choice = self
                        .console
                        .prompt("Enter account number to remove: ")
                        .unwrap_or_default();
                    let choice = choice.trim();
                    if !is_digits(choice) || !matches.iter().any(|m| m == choice) {
                        self.console.line(&p.dimmed("Cancelled"));
                        return Ok(());
                    }
                    identifier = choice.to_owned();
                }
            }
        }

        let Some(account_num) = self.resolve_account_identifier(&identifier)? else {
            return Err(Error::AccountNotFound(format!(
                "No account found with identifier: {identifier}"
            )));
        };
        let mut data = self.get_sequence_data()?.unwrap_or_default();
        let Some(info) = record_of(&data, &account_num).cloned() else {
            return Err(Error::AccountNotFound(format!(
                "Account-{account_num} does not exist"
            )));
        };
        let email = str_field(&info, "email").to_owned();
        let active = data.get("activeAccountNumber").cloned();

        // Checked before the prompt for a better experience; the chokepoint
        // in `delete_account_files` re-checks for every path.
        self.ensure_no_live_session(&account_num, &email, "--remove-account")?;
        if active.as_ref().map(value_str).as_deref() == Some(account_num.as_str()) {
            self.console.warning(&format!(
                "Warning: Account-{account_num} ({email}) is currently active"
            ));
        }
        if !assume_yes {
            let confirm = self
                .console
                .prompt(&format!(
                    "Are you sure you want to permanently remove Account-{account_num} \
                     ({email})? [y/N] "
                ))
                .unwrap_or_default();
            if confirm.to_lowercase() != "y" {
                self.console.line(&p.dimmed("Cancelled"));
                return Ok(());
            }
        }

        self.delete_account_files(&account_num, &email)?;
        accounts_mut(&mut data).remove(&account_num);
        let n: i64 = account_num.parse().unwrap_or_default();
        if let Some(seq) = data.get_mut("sequence").and_then(Value::as_array_mut) {
            seq.retain(|v| v.as_i64() != Some(n));
        }
        touch(self, &mut data);
        self.write_json(&self.sequence_file, &data)?;
        log::info!("Removed account {account_num}: {email}");
        self.console.line(&format!(
            "{} Account-{account_num} ({email})",
            p.accent("Removed")
        ));
        self.prune_mappings(&email, str_field(&info, "organizationUuid"))?;
        Ok(())
    }
}

/// Python's `str(value)` for a roster scalar.
fn value_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}
