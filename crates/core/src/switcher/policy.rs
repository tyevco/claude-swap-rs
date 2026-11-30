//! Per-account policy: which slots automatic selection may pick (`disabled`,
//! `fallback`), and each slot's auto-switch overrides (`threshold`,
//! `priority`).
//!
//! Every setting is a key on the slot's `sequence.json` record, popped rather
//! than written as a default, so a fleet that never sets one keeps a
//! byte-identical `sequence.json`. Keeping them on the record (not in a map
//! keyed by slot number) is what makes swap and move carry them with the
//! account. Readers take already-loaded data, so a pass over every slot is one
//! file read; they degrade rather than fail on a hand-edited value, while the
//! setters validate strictly before writing anything.
//!
//! A **fallback** account is modelled exactly on `disabled`: `"fallback":
//! true` on the record, absent when off. It stays in
//! [`Switcher::switchable_account_numbers`];
//! [`Switcher::primary_switchable_account_numbers`] leaves it out, so
//! auto-switch can move to it only when no primary account has headroom. A
//! slot both disabled and fallback is simply disabled.

use serde_json::{Map, Value};

use super::Switcher;
use super::roster::{SequenceData, record_mut, record_of, sequence_of, touch};
use crate::models::{AccountPolicy, normalize_account_priority, normalize_account_threshold};
use crate::{Error, Result, pyjson};

/// Python truthiness of a JSON value.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

impl Switcher {
    /// The fields a user puts on a managed slot, as opposed to the identity
    /// and provenance fields (email, uuid, org, added, kind) a re-login
    /// rewrites. `add --slot` and `add-token --slot` rebuild a record
    /// wholesale and carry exactly these across; a new per-account setting
    /// belongs here.
    pub const USER_ACCOUNT_SETTINGS: &'static [&'static str] =
        &["alias", "disabled", "fallback", "threshold", "priority"];

    /// The user-set fields of `record`, to reattach to a rebuilt one. Absent
    /// (or null) keys stay absent: every setter pops a cleared setting, and a
    /// copy must not reintroduce one.
    pub fn carried_settings(record: Option<&Map<String, Value>>) -> Map<String, Value> {
        let Some(record) = record else {
            return Map::new();
        };
        Self::USER_ACCOUNT_SETTINGS
            .iter()
            .filter_map(|key| {
                record
                    .get(*key)
                    .filter(|v| !v.is_null())
                    .map(|v| ((*key).to_owned(), v.clone()))
            })
            .collect()
    }

    /// Whether a slot is held out of rotation, in already-loaded data.
    pub fn disabled_from_data(data: &SequenceData, account_num: &str) -> bool {
        record_of(data, account_num).is_some_and(|r| truthy(r.get("disabled")))
    }

    /// Whether a slot is a fallback account, in already-loaded data.
    pub fn fallback_from_data(data: &SequenceData, account_num: &str) -> bool {
        record_of(data, account_num).is_some_and(|r| truthy(r.get("fallback")))
    }

    /// A slot's auto-switch overrides, from already-loaded data.
    ///
    /// **Degrades, never fails.** The strict validator runs at the write
    /// boundary; a value in the file may have been hand-edited, and a corrupt
    /// record must leave the account on the global default rather than stop
    /// the auto-switch loop. An unusable threshold reads as `None`
    /// ("inherit"), an unusable priority as 0.
    pub fn policy_from_data(data: &SequenceData, account_num: &str) -> AccountPolicy {
        let Some(record) = record_of(data, account_num) else {
            return AccountPolicy::default();
        };
        let threshold = match record.get("threshold") {
            None | Some(Value::Null) => None,
            Some(raw) => normalize_account_threshold(raw).ok(),
        };
        let priority =
            normalize_account_priority(record.get("priority").unwrap_or(&Value::from(0)))
                .unwrap_or(0);
        AccountPolicy {
            threshold,
            priority,
        }
    }

    /// Every managed slot's policy, from one sequence read, in sequence
    /// order. The engine calls this once per tick.
    pub fn account_policies(&self) -> Result<Vec<(String, AccountPolicy)>> {
        let data = self.get_sequence_data()?.unwrap_or_default();
        Ok(sequence_of(&data)
            .into_iter()
            .map(|num| {
                let policy = Self::policy_from_data(&data, &num);
                (num, policy)
            })
            .collect())
    }

    /// Slots eligible for automatic selection, in rotation order.
    ///
    /// Excludes slots without usable stored backups and disabled slots.
    /// Disabled slots stay managed and remain valid explicit `cswap switch
    /// <num|email>` targets; they are only held out of automatic rotation
    /// and the usage-aware strategies. Fallback slots are included; see
    /// [`Switcher::primary_switchable_account_numbers`].
    pub fn switchable_account_numbers(&self) -> Result<Vec<String>> {
        let data = self.get_sequence_data()?.unwrap_or_default();
        let mut out = Vec::new();
        for num in sequence_of(&data) {
            if self.account_is_switchable(&num)? && !Self::disabled_from_data(&data, &num) {
                out.push(num);
            }
        }
        Ok(out)
    }

    /// [`Switcher::switchable_account_numbers`] without fallback accounts:
    /// the rotation auto-switch prefers.
    pub fn primary_switchable_account_numbers(&self) -> Result<Vec<String>> {
        let data = self.get_sequence_data()?.unwrap_or_default();
        Ok(self
            .switchable_account_numbers()?
            .into_iter()
            .filter(|num| !Self::fallback_from_data(&data, num))
            .collect())
    }

    /// Whether a slot is held out of rotation.
    pub fn is_account_disabled(&self, account_num: &str) -> Result<bool> {
        let data = self.get_sequence_data()?.unwrap_or_default();
        Ok(Self::disabled_from_data(&data, account_num))
    }

    /// Whether a slot is a fallback account.
    pub fn is_account_fallback(&self, account_num: &str) -> Result<bool> {
        let data = self.get_sequence_data()?.unwrap_or_default();
        Ok(Self::fallback_from_data(&data, account_num))
    }

    /// Disabled slots, in sequence order.
    pub fn disabled_account_numbers(&self) -> Result<Vec<String>> {
        let data = self.get_sequence_data()?.unwrap_or_default();
        Ok(sequence_of(&data)
            .into_iter()
            .filter(|num| Self::disabled_from_data(&data, num))
            .collect())
    }

    /// Fallback slots, in sequence order (disabled ones included: they are
    /// still marked).
    pub fn fallback_account_numbers(&self) -> Result<Vec<String>> {
        let data = self.get_sequence_data()?.unwrap_or_default();
        Ok(sequence_of(&data)
            .into_iter()
            .filter(|num| Self::fallback_from_data(&data, num))
            .collect())
    }

    /// Resolve an identifier for a policy write: `(account_num, email,
    /// data)`, the record present in `data`. Every failure happens before
    /// any write, so a rejected call leaves `sequence.json` byte-identical.
    pub fn resolve_for_policy_write(
        &self,
        identifier: &str,
    ) -> Result<(String, String, SequenceData)> {
        if !self.sequence_file.exists() {
            return Err(Error::Config("No accounts are managed yet".into()));
        }
        // resolve_account migrates org fields and fails on ambiguity.
        let (num, email, _) = self.resolve_account(identifier)?;
        let data = self.get_sequence_data()?.unwrap_or_default();
        if record_of(&data, &num).is_none() {
            return Err(Error::AccountNotFound(format!(
                "Account-{num} does not exist"
            )));
        }
        Ok((num, email, data))
    }

    /// Set or clear (`None`) one account's own switch-away threshold.
    ///
    /// The per-account value replaces `autoswitch.threshold` for this account
    /// in both directions: the departure gate reads the active account's,
    /// the landing gate each candidate's. Clearing pops the key.
    ///
    /// [`Error::InvalidValue`] for a value outside
    /// [`crate::models::ACCOUNT_THRESHOLD_MIN`]..=`MAX` (or not a number),
    /// raised before any write.
    pub fn set_account_threshold(&self, identifier: &str, threshold: Option<&Value>) -> Result<()> {
        let normalized = threshold
            .map(normalize_account_threshold)
            .transpose()
            .map_err(|e| Error::InvalidValue(e.0))?;
        let (num, email, mut data) = self.resolve_for_policy_write(identifier)?;
        let p = &self.console.printer;
        let record = record_of(&data, &num).expect("checked by resolve_for_policy_write");
        match normalized {
            None if !record.contains_key("threshold") => {
                self.console.line(&p.dimmed(&format!(
                    "Account-{num} ({email}) has no threshold override — already using the \
                     global default."
                )));
                return Ok(());
            }
            Some(n) if record.get("threshold").and_then(Value::as_f64) == Some(n) => {
                self.console.line(&p.dimmed(&format!(
                    "Account-{num} ({email}) is already at {}%.",
                    pyjson::format_g(n)
                )));
                return Ok(());
            }
            _ => {}
        }
        let record = record_mut(&mut data, &num).expect("checked above");
        match normalized {
            None => {
                record.shift_remove("threshold");
            }
            Some(n) => {
                record.insert("threshold".into(), Value::from(n));
            }
        }
        touch(self, &mut data);
        self.write_json(&self.sequence_file, &data)?;
        match normalized {
            None => {
                log::info!("Cleared threshold for account {num}: {email}");
                self.console.line(&format!(
                    "{} threshold for Account-{num} ({email}) — now using the global default.",
                    p.accent("Cleared")
                ));
            }
            Some(n) => {
                let g = pyjson::format_g(n);
                log::info!("Set threshold {g} for account {num}: {email}");
                self.console.line(&format!(
                    "{} Account-{num} ({email}) threshold to {g}%.",
                    p.accent("Set")
                ));
            }
        }
        Ok(())
    }

    /// Set a priority tier, or remove it with `None`/0. Validated before
    /// writing ([`Error::InvalidValue`]).
    pub fn set_account_priority(&self, identifier: &str, priority: Option<&Value>) -> Result<()> {
        let normalized = match priority {
            None => 0,
            Some(v) => normalize_account_priority(v).map_err(|e| Error::InvalidValue(e.0))?,
        };
        let (num, email, mut data) = self.resolve_for_policy_write(identifier)?;
        let record = record_mut(&mut data, &num).expect("checked by resolve_for_policy_write");
        let changed = if normalized != 0 {
            let changed = record.get("priority").and_then(Value::as_f64) != Some(normalized as f64);
            record.insert("priority".into(), Value::from(normalized));
            changed
        } else {
            record.shift_remove("priority").is_some()
        };
        if changed {
            touch(self, &mut data);
            self.write_json(&self.sequence_file, &data)?;
        }
        self.console.line(&format!(
            "Account-{num} ({email}) priority: {normalized} (used by priority-consume-first)."
        ));
        Ok(())
    }

    /// Hold an account out of rotation (`true`) or return it.
    ///
    /// Disabling only affects automatic selection: the auto-switch engine,
    /// bare `cswap switch` rotation and the `best` / `next-available`
    /// strategies skip disabled slots. The account stays managed and is still
    /// a valid explicit `cswap switch <num|email>` target. Re-enabling
    /// restores it in its original sequence position.
    pub fn set_account_disabled(&self, identifier: &str, disabled: bool) -> Result<()> {
        let (num, email, mut data) = self.resolve_for_policy_write(identifier)?;
        let p = &self.console.printer;
        let verb = if disabled { "disabled" } else { "enabled" };
        let record = record_mut(&mut data, &num).expect("checked by resolve_for_policy_write");
        if truthy(record.get("disabled")) == disabled {
            self.console
                .line(&p.dimmed(&format!("Account-{num} ({email}) is already {verb}.")));
            return Ok(());
        }
        if disabled {
            record.insert("disabled".into(), Value::Bool(true));
        } else {
            record.shift_remove("disabled");
        }
        touch(self, &mut data);
        self.write_json(&self.sequence_file, &data)?;
        let capitalized = if disabled { "Disabled" } else { "Enabled" };
        log::info!("{capitalized} account {num}: {email}");
        self.console.line(&format!(
            "{} Account-{num} ({email}).",
            p.accent(capitalized)
        ));
        if disabled {
            if is_active(&data, &num) {
                self.console.line(&p.dimmed(
                    "  It is the active account — it stays live until you switch away; it \
                     just won't be an automatic switch target.",
                ));
            }
            if self.switchable_account_numbers()?.is_empty() {
                self.console.warning(
                    "  No accounts remain in rotation — auto-switch and bare switch have \
                     nothing to pick. Re-enable one with cswap enable <num|email>.",
                );
            }
        } else {
            self.console
                .line(&p.dimmed("  It is back in the rotation."));
        }
        Ok(())
    }

    /// Mark an account as a fallback (`true`) or return it to the primary
    /// rotation.
    ///
    /// A fallback account stays in rotation and remains a valid explicit
    /// switch target; auto-switch moves to it only when no primary account
    /// has headroom. Like `disabled`, the flag is stored as `"fallback":
    /// true` and popped when cleared, and it survives a re-login.
    pub fn set_account_fallback(&self, identifier: &str, fallback: bool) -> Result<()> {
        let (num, email, mut data) = self.resolve_for_policy_write(identifier)?;
        let p = &self.console.printer;
        let record = record_mut(&mut data, &num).expect("checked by resolve_for_policy_write");
        if truthy(record.get("fallback")) == fallback {
            let state = if fallback {
                "a fallback account"
            } else {
                "not a fallback account"
            };
            self.console
                .line(&p.dimmed(&format!("Account-{num} ({email}) is already {state}.")));
            return Ok(());
        }
        if fallback {
            record.insert("fallback".into(), Value::Bool(true));
        } else {
            record.shift_remove("fallback");
        }
        touch(self, &mut data);
        self.write_json(&self.sequence_file, &data)?;
        if fallback {
            log::info!("Marked account {num} as fallback: {email}");
            self.console.line(&format!(
                "{} Account-{num} ({email}) as a fallback account.",
                p.accent("Marked")
            ));
            if is_active(&data, &num) {
                self.console.line(&p.dimmed(
                    "  It is the active account — it stays live until you switch away; \
                     auto-switch will prefer the other accounts.",
                ));
            }
            if self.primary_switchable_account_numbers()?.is_empty() {
                self.console.warning(
                    "  No primary accounts remain in rotation — auto-switch has only \
                     fallback accounts to pick from.",
                );
            }
        } else {
            log::info!("Unmarked account {num} as fallback: {email}");
            self.console.line(&format!(
                "{} Account-{num} ({email}) as a fallback account.",
                p.accent("Unmarked")
            ));
            self.console
                .line(&p.dimmed("  It is back in the primary rotation."));
        }
        Ok(())
    }

    /// `"api_key"` or `"oauth"` (setup-tokens read as OAuth).
    pub fn account_kind_for(&self, account_num: &str) -> Result<&'static str> {
        self.account_kind(Some(account_num))
    }
}

/// Whether `activeAccountNumber` names `num` (`str(active) == num`).
fn is_active(data: &SequenceData, num: &str) -> bool {
    match data.get("activeAccountNumber") {
        Some(Value::String(s)) => s == num,
        Some(Value::Number(n)) => n.to_string() == num,
        _ => false,
    }
}
