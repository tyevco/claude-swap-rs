//! The account roster (`sequence.json`) and identity lookups.
//!
//! `sequence.json` is `{"activeAccountNumber", "lastUpdated", "sequence",
//! "accounts"}`: `accounts` maps a slot number (a string key) to its record,
//! `sequence` lists the slot numbers (integers) in rotation order, kept
//! sorted. A record is hand-editable JSON: unknown keys are preserved by every
//! write, and the readers here degrade rather than fail on odd shapes.

use std::path::Path;

use serde_json::{Map, Value};

use super::Switcher;
use crate::credentials::services::resolve_lenient;
use crate::mappings::MappingStore;
use crate::models::{get_timestamp, normalize_alias, org_tag_shown};
use crate::settings::load_ui_settings;
use crate::{Error, Result};

/// A decoded `sequence.json`.
pub type SequenceData = Map<String, Value>;

/// The `accounts` map, when it is one.
pub fn accounts_of(data: &SequenceData) -> Option<&Map<String, Value>> {
    data.get("accounts").and_then(Value::as_object)
}

/// A slot's record, when it is a non-empty object (Python's `if not record`
/// treats an empty one as missing).
pub fn record_of<'a>(data: &'a SequenceData, num: &str) -> Option<&'a Map<String, Value>> {
    accounts_of(data)?
        .get(num)
        .and_then(Value::as_object)
        .filter(|r| !r.is_empty())
}

/// [`record_of`], mutably.
pub fn record_mut<'a>(data: &'a mut SequenceData, num: &str) -> Option<&'a mut Map<String, Value>> {
    data.get_mut("accounts")?
        .as_object_mut()?
        .get_mut(num)
        .and_then(Value::as_object_mut)
        .filter(|r| !r.is_empty())
}

/// `record.get(key, "")` for a string field; anything else reads as `""`.
pub fn str_field<'a>(record: &'a Map<String, Value>, key: &str) -> &'a str {
    record.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// The slot numbers in `sequence`, as strings, in stored order.
pub fn sequence_of(data: &SequenceData) -> Vec<String> {
    data.get("sequence")
        .and_then(Value::as_array)
        .map(|seq| {
            seq.iter()
                .map(|n| match n {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `str.isdigit()` for the ASCII digits slot numbers are written in.
pub(crate) fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Stamp `lastUpdated` with the current time.
pub(crate) fn touch(sw: &Switcher, data: &mut SequenceData) {
    data.insert("lastUpdated".into(), Value::String(get_timestamp(&sw.env)));
}

impl Switcher {
    /// Create an empty `sequence.json` if there is none.
    pub fn init_sequence_file(&self) -> Result<()> {
        if self.sequence_file.exists() {
            return Ok(());
        }
        let mut data = Map::new();
        data.insert("activeAccountNumber".into(), Value::Null);
        data.insert(
            "lastUpdated".into(),
            Value::String(get_timestamp(&self.env)),
        );
        data.insert("sequence".into(), Value::Array(Vec::new()));
        data.insert("accounts".into(), Value::Object(Map::new()));
        self.write_json(&self.sequence_file, &data)
    }

    /// The roster. `None` ONLY when it does not exist yet.
    ///
    /// Strict: a torn or unreadable `sequence.json` is [`Error::Config`],
    /// never "no accounts". Measured on a torn file with a resident slot 1:
    /// `add_account` read it as empty, numbered the new account 1, overwrote
    /// the live credential backup, and then died. Guarding each caller would
    /// be dozens of edits that the next one forgets; the distinction belongs
    /// in the reader.
    pub fn get_sequence_data(&self) -> Result<Option<SequenceData>> {
        self.read_json_strict(&self.sequence_file)
    }

    /// [`Switcher::get_sequence_data`], after backfilling org fields onto
    /// records that predate org support.
    pub fn get_sequence_data_migrated(&self) -> Result<Option<SequenceData>> {
        let data = self.get_sequence_data()?;
        let Some(d) = data.as_ref().filter(|d| !d.is_empty()) else {
            return Ok(data);
        };
        let needs = accounts_of(d).is_some_and(|accounts| {
            accounts.values().any(|a| {
                a.as_object()
                    .is_some_and(|a| !a.contains_key("organizationUuid"))
            })
        });
        if needs {
            self.migrate_org_fields()?;
            return self.get_sequence_data();
        }
        Ok(data)
    }

    /// Backfill `organizationUuid`/`organizationName` for accounts added
    /// before org support: the live config for the active account (it is
    /// authoritative), else the slot's backup config, else empty.
    pub fn migrate_org_fields(&self) -> Result<()> {
        let Some(mut data) = self.get_sequence_data()?.filter(|d| !d.is_empty()) else {
            return Ok(());
        };
        let (mut live_email, mut live_org_uuid, mut live_org_name) =
            (String::new(), String::new(), String::new());
        let config_path = self.claude_config_path();
        if config_path.exists()
            && let Some(config) = self.read_json(&config_path)
            && let Some(account) = config.get("oauthAccount").and_then(Value::as_object)
        {
            live_email = str_field(account, "emailAddress").to_owned();
            live_org_uuid = str_field(account, "organizationUuid").to_owned();
            live_org_name = str_field(account, "organizationName").to_owned();
        }

        let mut updated = false;
        let nums: Vec<String> = accounts_of(&data)
            .map(|a| a.keys().cloned().collect())
            .unwrap_or_default();
        for num in nums {
            let Some(account) = data
                .get("accounts")
                .and_then(Value::as_object)
                .and_then(|a| a.get(&num))
                .and_then(Value::as_object)
            else {
                continue;
            };
            if account.contains_key("organizationUuid") {
                continue;
            }
            let email = str_field(account, "email").to_owned();
            let (org_uuid, org_name) = if !live_email.is_empty() && email == live_email {
                (live_org_uuid.clone(), live_org_name.clone())
            } else {
                let config_text = self.read_account_config(&num, &email)?;
                if config_text.is_empty() {
                    (String::new(), String::new())
                } else {
                    match serde_json::from_str::<Value>(&config_text) {
                        Ok(Value::Object(config)) => {
                            match config.get("oauthAccount").and_then(Value::as_object) {
                                Some(oauth) => (
                                    str_field(oauth, "organizationUuid").to_owned(),
                                    str_field(oauth, "organizationName").to_owned(),
                                ),
                                None => (String::new(), String::new()),
                            }
                        }
                        _ => (String::new(), String::new()),
                    }
                }
            };
            if let Some(account) = data
                .get_mut("accounts")
                .and_then(Value::as_object_mut)
                .and_then(|a| a.get_mut(&num))
                .and_then(Value::as_object_mut)
            {
                account.insert("organizationUuid".into(), Value::String(org_uuid));
                account.insert("organizationName".into(), Value::String(org_name));
            }
            updated = true;
        }
        if updated {
            touch(self, &mut data);
            self.write_json(&self.sequence_file, &data)?;
        }
        Ok(())
    }

    /// The next free slot number: one past the highest.
    pub fn get_next_account_number(&self) -> Result<i64> {
        let data = self.get_sequence_data()?;
        let Some(accounts) = data
            .as_ref()
            .and_then(accounts_of)
            .filter(|a| !a.is_empty())
        else {
            return Ok(1);
        };
        Ok(accounts
            .keys()
            .filter_map(|k| k.parse::<i64>().ok())
            .max()
            .unwrap_or(0)
            + 1)
    }

    /// The live login's `(email, org_uuid)` from Claude Code's config.
    /// One reader for both: two copies once drifted apart over whether a
    /// null `organizationUuid` normalises to `""`.
    pub fn get_current_account(&self) -> Option<(String, String)> {
        self.get_current_identity_triple()
            .map(|(email, org, _)| (email, org))
    }

    /// `(email, org_uuid, account_uuid)` from ONE read of the live config,
    /// so a `/login` landing between two reads cannot pair one account's
    /// identity with another's.
    pub fn get_current_identity_triple(&self) -> Option<(String, String, String)> {
        let config_path = self.claude_config_path();
        if !config_path.exists() {
            return None;
        }
        let data = self.read_json(&config_path).filter(|d| !d.is_empty())?;
        let empty = Map::new();
        let account = data
            .get("oauthAccount")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let email = str_field(account, "emailAddress");
        if email.is_empty() {
            return None;
        }
        Some((
            email.to_owned(),
            str_field(account, "organizationUuid").to_owned(),
            str_field(account, "accountUuid").to_owned(),
        ))
    }

    /// The slot holding (email, organizationUuid), if any. A record without
    /// `organizationUuid` matches an empty org (a legacy personal account).
    pub fn find_account_slot(
        data: &SequenceData,
        email: &str,
        organization_uuid: &str,
    ) -> Option<String> {
        accounts_of(data)?
            .iter()
            .find(|(_, account)| {
                account.get("email").and_then(Value::as_str) == Some(email)
                    && account
                        .get("organizationUuid")
                        .map_or(Some(""), Value::as_str)
                        == Some(organization_uuid)
            })
            .map(|(num, _)| num.clone())
    }

    /// Whether (email, organizationUuid) is managed.
    pub fn account_exists(&self, email: &str, organization_uuid: &str) -> Result<bool> {
        Ok(self
            .get_sequence_data()?
            .is_some_and(|d| Self::find_account_slot(&d, email, organization_uuid).is_some()))
    }

    /// A slot's stored kind: `"api_key"` or `"oauth"` (the default; slots
    /// added before the field existed read as OAuth).
    pub fn account_kind(&self, account_num: Option<&str>) -> Result<&'static str> {
        let Some(num) = account_num else {
            return Ok("oauth");
        };
        let data = self.get_sequence_data()?.unwrap_or_default();
        let kind = accounts_of(&data)
            .and_then(|a| a.get(num))
            .and_then(|r| r.get("kind"))
            .and_then(Value::as_str);
        Ok(if kind == Some("api_key") {
            "api_key"
        } else {
            "oauth"
        })
    }

    /// Display tag for an account's org context: the org name or `personal`.
    pub fn display_tag(org_name: &str) -> &str {
        if org_name.is_empty() {
            "personal"
        } else {
            org_name
        }
    }

    /// ` [org]` for a per-account listing row, or `""` when `ui.orgTag`
    /// (`mode`) hides it; `emails` lists every managed account's email.
    pub fn tag_suffix<S: AsRef<str>>(
        &self,
        mode: &str,
        emails: &[S],
        email: &str,
        org_name: &str,
    ) -> String {
        if !org_tag_shown(mode, email, emails) {
            return String::new();
        }
        let tag = format!("[{}]", Self::display_tag(org_name));
        format!(" {}", self.console.printer.muted(&tag))
    }

    /// The slot whose alias matches (case-insensitive). An empty alias never
    /// matches: aliasless records store no key, and comparing against `""`
    /// would match the first of them.
    pub fn find_account_by_alias(&self, alias: &str) -> Result<Option<String>> {
        if alias.is_empty() {
            return Ok(None);
        }
        let Some(data) = self.get_sequence_data()?.filter(|d| !d.is_empty()) else {
            return Ok(None);
        };
        let key = alias.to_lowercase();
        Ok(accounts_of(&data).and_then(|accounts| {
            accounts
                .iter()
                .find(|(_, a)| {
                    a.get("alias")
                        .and_then(Value::as_str)
                        .is_some_and(|x| x.to_lowercase() == key)
                })
                .map(|(num, _)| num.clone())
        }))
    }

    /// The slot already using `alias`, other than `exclude_num`.
    pub fn alias_in_use(&self, alias: &str, exclude_num: Option<&str>) -> Result<Option<String>> {
        Ok(self
            .find_account_by_alias(alias)?
            .filter(|num| Some(num.as_str()) != exclude_num))
    }

    /// Resolve a number, alias or email to a slot number (that precedence).
    /// A number passes through unchecked. [`Error::Config`] when the email
    /// matches several accounts.
    pub fn resolve_account_identifier(&self, identifier: &str) -> Result<Option<String>> {
        if is_digits(identifier) {
            return Ok(Some(identifier.to_owned()));
        }
        let Some(data) = self.get_sequence_data()?.filter(|d| !d.is_empty()) else {
            return Ok(None);
        };
        if let Some(num) = self.find_account_by_alias(identifier)? {
            return Ok(Some(num));
        }
        let matches: Vec<&String> = accounts_of(&data)
            .map(|accounts| {
                accounts
                    .iter()
                    .filter(|(_, a)| a.get("email").and_then(Value::as_str) == Some(identifier))
                    .map(|(num, _)| num)
                    .collect()
            })
            .unwrap_or_default();
        match matches.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some((*one).clone())),
            many => {
                let details: Vec<String> = many
                    .iter()
                    .map(|num| {
                        let org = record_of(&data, num)
                            .map(|r| str_field(r, "organizationName"))
                            .filter(|o| !o.is_empty())
                            .unwrap_or("personal");
                        format!("{num} [{org}]")
                    })
                    .collect();
                Err(Error::Config(format!(
                    "Email '{identifier}' is ambiguous — matches accounts: {}. \
                     Use account number instead (e.g., cswap --switch-to 1).",
                    details.join(", ")
                )))
            }
        }
    }

    /// Resolve NUM|EMAIL|ALIAS to `(account_num, email, organizationUuid)`.
    ///
    /// Ambiguity is a hard error rather than a prompt: session mode ends in
    /// an exec, so callers need a deterministic resolution.
    pub fn resolve_account(&self, identifier: &str) -> Result<(String, String, String)> {
        self.get_sequence_data_migrated()?;
        let num = self.require_identifier(identifier)?;
        let data = self.get_sequence_data()?.unwrap_or_default();
        let record = record_of(&data, &num)
            .ok_or_else(|| Error::AccountNotFound(format!("Account-{num} does not exist")))?;
        Ok((
            num.clone(),
            str_field(record, "email").to_owned(),
            str_field(record, "organizationUuid").to_owned(),
        ))
    }

    /// [`Switcher::resolve_account_identifier`], with no match an error.
    pub(crate) fn require_identifier(&self, identifier: &str) -> Result<String> {
        self.resolve_account_identifier(identifier)?.ok_or_else(|| {
            Error::AccountNotFound(format!("No account found with identifier: {identifier}"))
        })
    }

    /// Set (or rename) the alias of the account `identifier` names (a number,
    /// email or existing alias). Returns `(account_num, normalized_alias)`.
    pub fn set_alias(&self, identifier: &str, alias: &str) -> Result<(String, String)> {
        self.refuse_session_shell()?;
        let normalized = normalize_alias(alias).map_err(|e| Error::Validation(e.0))?;
        self.get_sequence_data_migrated()?;
        let num = self.require_identifier(identifier)?;
        let mut data = self.get_sequence_data()?.unwrap_or_default();
        if record_of(&data, &num).is_none() {
            return Err(Error::AccountNotFound(format!(
                "Account-{num} does not exist"
            )));
        }
        if let Some(other) = self.alias_in_use(&normalized, Some(&num))? {
            return Err(Error::Config(format!(
                "Alias '{normalized}' is already used by account {other}"
            )));
        }
        if let Some(record) = record_mut(&mut data, &num) {
            record.insert("alias".into(), Value::String(normalized.clone()));
        }
        touch(self, &mut data);
        self.write_json(&self.sequence_file, &data)?;
        Ok((num, normalized))
    }

    /// Clear an account's alias; the slot number. Clearing an unset alias
    /// succeeds without writing.
    pub fn unset_alias(&self, identifier: &str) -> Result<String> {
        self.refuse_session_shell()?;
        self.get_sequence_data_migrated()?;
        let num = self.require_identifier(identifier)?;
        let mut data = self.get_sequence_data()?.unwrap_or_default();
        let Some(record) = record_mut(&mut data, &num) else {
            return Err(Error::AccountNotFound(format!(
                "Account-{num} does not exist"
            )));
        };
        if record.shift_remove("alias").is_some() {
            touch(self, &mut data);
            self.write_json(&self.sequence_file, &data)?;
        }
        Ok(num)
    }

    /// Every set alias as `(account_num, alias, email)`, in slot-number order.
    pub fn list_aliases(&self) -> Result<Vec<(String, String, String)>> {
        let data = self.get_sequence_data_migrated()?.unwrap_or_default();
        let mut rows: Vec<(String, String, String)> = accounts_of(&data)
            .map(|accounts| {
                accounts
                    .iter()
                    .filter_map(|(num, a)| {
                        let alias = a.get("alias").and_then(Value::as_str)?;
                        (!alias.is_empty()).then(|| {
                            (
                                num.clone(),
                                alias.to_owned(),
                                a.get("email")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned(),
                            )
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        rows.sort_by_key(|r| r.0.parse::<i64>().unwrap_or(i64::MAX));
        Ok(rows)
    }

    /// A slot's stored email; `""` when unknown.
    pub fn account_email(&self, account_num: &str) -> Result<String> {
        let data = self.get_sequence_data()?.unwrap_or_default();
        Ok(accounts_of(&data)
            .and_then(|a| a.get(account_num))
            .and_then(Value::as_object)
            .map(|r| str_field(r, "email").to_owned())
            .unwrap_or_default())
    }

    /// The slot of the live login; `None` when there is none or it is not
    /// managed.
    ///
    /// Deliberately no fallback to the recorded `activeAccountNumber`: an
    /// unmanaged live login must answer `None`, never a guessed slot, so the
    /// auto-switch engine cannot evaluate the wrong account's usage and
    /// overwrite a login cswap does not own. [`Switcher::has_live_login`]
    /// tells the two `None` cases apart.
    pub fn current_account_number(&self) -> Result<Option<String>> {
        let Some((email, org)) = self.get_current_account() else {
            return Ok(None);
        };
        let data = self.get_sequence_data()?.unwrap_or_default();
        Ok(Self::find_account_slot(&data, &email, &org))
    }

    /// Whether Claude Code's config carries any live account identity.
    pub fn has_live_login(&self) -> bool {
        self.get_current_account().is_some()
    }

    /// A slot's stored identity: `{"email", "organizationUuid", "uuid"}`.
    pub fn account_identity(&self, account_num: &str) -> Result<Map<String, Value>> {
        let data = self.get_sequence_data()?.unwrap_or_default();
        let empty = Map::new();
        let acct = accounts_of(&data)
            .and_then(|a| a.get(account_num))
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let mut out = Map::new();
        out.insert("email".into(), str_field(acct, "email").into());
        out.insert(
            "organizationUuid".into(),
            str_field(acct, "organizationUuid").into(),
        );
        out.insert("uuid".into(), str_field(acct, "uuid").trim().into());
        Ok(out)
    }

    /// Record a resolved account uuid on a slot that lacks one.
    ///
    /// Only ever fills an empty uuid (add-token placeholders): an existing
    /// uuid is identity and is never rewritten. With `expected_email` /
    /// `expected_org`, the slot must still hold that identity under the lock,
    /// so a remove/re-add landing in the gap does not get its predecessor's
    /// uuid. The caller must NOT hold the account lock.
    pub fn backfill_account_uuid(
        &self,
        account_num: &str,
        uuid: &str,
        expected_email: Option<&str>,
        expected_org: Option<&str>,
    ) -> Result<()> {
        if uuid.is_empty() {
            return Ok(());
        }
        let _lock = self.account_lock()?;
        let mut data = self.get_sequence_data()?.unwrap_or_default();
        let Some(acct) = data
            .get_mut("accounts")
            .and_then(Value::as_object_mut)
            .and_then(|a| a.get_mut(account_num))
            .and_then(Value::as_object_mut)
        else {
            return Ok(());
        };
        let fill = str_field(acct, "uuid").trim().is_empty()
            && expected_email.is_none_or(|e| acct.get("email").and_then(Value::as_str) == Some(e))
            && expected_org.is_none_or(|o| str_field(acct, "organizationUuid") == o);
        if fill {
            acct.insert("uuid".into(), Value::String(uuid.to_owned()));
            touch(self, &mut data);
            self.write_json(&self.sequence_file, &data)?;
        }
        Ok(())
    }

    /// The slot a directory is mapped to, for `cswap run`: `(None, None)`
    /// when no mapping covers it, `(None, Some(email))` when the mapped
    /// account was removed, `(Some(slot), Some(email))` when it resolves.
    pub fn slot_for_directory(&self, directory: &Path) -> Result<(Option<String>, Option<String>)> {
        let Some((_, entry)) =
            MappingStore::new(self.env.clone(), &self.backup_dir).resolve(directory)
        else {
            return Ok((None, None));
        };
        let empty = Map::new();
        let entry = entry.as_object().unwrap_or(&empty);
        let email = str_field(entry, "email").to_owned();
        let seq = self.get_sequence_data_migrated()?.unwrap_or_default();
        let slot = Self::find_account_slot(&seq, &email, str_field(entry, "organizationUuid"));
        Ok((slot, Some(email)))
    }

    /// Print every directory-to-account mapping (`cswap map`).
    pub fn list_mappings(&self) -> Result<()> {
        let p = &self.console.printer;
        let mappings = MappingStore::new(self.env.clone(), &self.backup_dir).all();
        if mappings.is_empty() {
            self.console.line(&p.dimmed("No directory mappings yet."));
            self.console
                .line(&p.muted("Map one with: cswap map <NUM|EMAIL> [PATH]"));
            return Ok(());
        }
        let seq = self.get_sequence_data_migrated()?.unwrap_or_default();
        let tag_mode = load_ui_settings(&self.backup_dir).org_tag;
        let emails: Vec<String> = accounts_of(&seq)
            .map(|a| {
                a.values()
                    .map(|r| {
                        r.get("email")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned()
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.console.line(&p.bolded("Directory mappings:"));
        let mut paths: Vec<&String> = mappings.keys().collect();
        paths.sort();
        let empty = Map::new();
        for path in paths {
            let entry = mappings[path].as_object().unwrap_or(&empty);
            let email = str_field(entry, "email");
            let org_uuid = str_field(entry, "organizationUuid");
            match Self::find_account_slot(&seq, email, org_uuid) {
                Some(slot) => {
                    let org_name = accounts_of(&seq)
                        .and_then(|a| a.get(&slot))
                        .and_then(Value::as_object)
                        .map(|r| str_field(r, "organizationName"))
                        .unwrap_or_default();
                    let tag = self.tag_suffix(&tag_mode, &emails, email, org_name);
                    self.console
                        .line(&format!("  {path} {} {slot}: {email}{tag}", p.dimmed("→")));
                }
                None => self.console.line(&format!(
                    "  {path} {} {email} {}",
                    p.dimmed("→"),
                    p.muted("(account removed)")
                )),
            }
        }
        Ok(())
    }

    /// Refuse a live-store or roster mutation from inside a `cswap run` shell.
    ///
    /// A `CLAUDE_CONFIG_DIR` inside a session profile means this shell IS a
    /// session: its live store is the profile, not the default login, so a
    /// switch, add, remove, swap, move or alias change here would act on the
    /// wrong live store (`remove_account` would delete the very profile it
    /// runs in). Every entry point that mutates the live store or the roster
    /// calls this; there is no single chokepoint.
    pub fn refuse_session_shell(&self) -> Result<()> {
        let Some(cfg_dir) = self.env.var_nonempty("CLAUDE_CONFIG_DIR") else {
            return Ok(());
        };
        let (Ok(cfg), Ok(sessions)) = (
            resolve_lenient(Path::new(cfg_dir)),
            resolve_lenient(&self.backup_dir.join("sessions")),
        ) else {
            return Ok(());
        };
        if !cfg.starts_with(&sessions) {
            return Ok(());
        }
        Err(Error::Switch(
            "This shell is inside a cswap run session profile (CLAUDE_CONFIG_DIR points \
             at it). Mutating accounts here would operate on the wrong live store — \
             unset CLAUDE_CONFIG_DIR or run from a normal shell."
                .into(),
        ))
    }
}
