//! `cswap switch` and `cswap switch <n>`: picking the target. Ports
//! `_switch_result_from_op`, `_switch_noop`, `switch` and `switch_to`; the
//! switch itself is [`super::perform`].
//!
//! ## Fallback accounts in the rotation
//!
//! Plain rotation and `next-available` pass over fallback accounts the first
//! time round and remember them. Only when that pass finds no target (every
//! other primary is disabled, broken or, for `next-available`, at its limit)
//! are the remembered fallback accounts tried, in rotation order and with the
//! same at-limit skip. When every other primary is merely at its limit,
//! `next-available` moves to a fallback account only while the current
//! account is itself over its own switch line (the rule
//! [`Switcher::select_best_switchable`] applies to "stay"); otherwise it
//! stays, as it does without fallback accounts. The fresh-machine path does
//! not activate a fallback account as its preferred slot while another usable
//! slot exists. An explicit `cswap switch <n>` may always name one.

use serde_json::Value;

use super::Switcher;
use super::perform::{Provenance, SelfSwitch, SwitchOp};
use super::roster::{SequenceData, accounts_of, is_digits, record_of, sequence_of, str_field};
use super::select::UsageByAccount;
use crate::json_output::{account_ref, switch_noop, switch_result};
use crate::{Error, Result, oauth};

/// The usage-aware strategies `switch` takes; anything else is a plain
/// rotation.
fn strategy_label(strategy: Option<&str>) -> &'static str {
    match strategy {
        Some("best") => "best",
        Some("next-available") => "next-available",
        _ => "rotation",
    }
}

/// Why a rotation candidate was passed over.
enum Skip {
    /// Not a target: disabled, or no stored login.
    Broken,
    /// At its limit (`next-available`).
    Exhausted,
    /// A fallback account, remembered for the second pass.
    Fallback,
}

impl Switcher {
    /// A switch result from what [`Switcher::perform_switch`] returned.
    fn switch_result_from_op(op: SwitchOp, strategy: &str, mut extra: Vec<String>) -> Value {
        extra.extend(op.warnings);
        switch_result(op.from, op.to, strategy, extra)
    }

    /// A "skipping" line on the console, or a warning in JSON mode.
    fn note_skip(&self, json_output: bool, warnings: &mut Vec<String>, json: String, text: String) {
        if json_output {
            warnings.push(json);
        } else {
            self.console.line(&format!(
                "{} {text}",
                self.console.printer.accent("Skipping")
            ));
        }
    }

    /// Switch to the next account in the rotation.
    ///
    /// `strategy` picks the target by usage: `"best"` jumps to the
    /// switchable account with the most remaining 5h/7d quota instead of
    /// advancing; `"next-available"` rotates, skipping accounts at their
    /// 5h/7d limit; anything else (`None`) is a plain rotation. `models` are
    /// per-model weekly windows folded into every usage comparison of the
    /// usage-aware strategies (parsed display names or `all`; see
    /// [`oauth::relevant_windows`]); `model_source` says where they came from
    /// (`"cli"` or `"autoswitch.model"`), announced up front so a configured
    /// list never steers the pick silently.
    ///
    /// `best` only switches when it can prove another account has more
    /// remaining quota; otherwise it stays (a plain `cswap switch` still
    /// rotates). `next-available` falls back to plain rotation when usage is
    /// unavailable. Both apply only with a live Claude login; the
    /// fresh-machine path ignores them. Fallback accounts: see the module
    /// doc.
    ///
    /// With `json_output` returns the schema-v1 result and prints nothing;
    /// otherwise prints and returns `None`.
    pub fn switch<S: AsRef<str>>(
        &self,
        strategy: Option<&str>,
        json_output: bool,
        models: &[S],
        model_source: Option<&str>,
    ) -> Result<Option<Value>> {
        let label = strategy_label(strategy);
        let p = &self.console.printer;
        let mut warnings: Vec<String> = Vec::new();
        // Model limits only steer the usage-aware strategies.
        let models: Vec<&str> = if label == "rotation" {
            Vec::new()
        } else {
            models.iter().map(AsRef::as_ref).collect()
        };
        if !models.is_empty() && !json_output {
            let source = match model_source {
                Some("cli") => Some("--model"),
                other => other,
            };
            let from = source.map_or(String::new(), |s| format!(" (from {s})"));
            self.console.line(&p.dimmed(&format!(
                "Using configured model limits: {}{from}",
                models.join(", ")
            )));
        }

        if !self.sequence_file.exists() {
            return Err(Error::Config("No accounts are managed yet".into()));
        }
        let identity = self.get_current_account();
        self.get_sequence_data_migrated()?;

        let Some((current_email, current_org)) = identity else {
            return self.switch_fresh_machine(label, json_output, warnings);
        };

        if !self.account_exists(&current_email, &current_org)? {
            // JSON mode never auto-adds (a surprising side effect in
            // automation): a structured no-op instead.
            if json_output {
                let r = account_ref(None, &current_email);
                return Ok(Some(switch_noop(
                    label,
                    "unmanaged-account",
                    "Active account is not managed; run cswap --add-account",
                    Some(r.clone()),
                    Some(r),
                    Vec::new(),
                )));
            }
            self.console.line(&format!(
                "{} Active account '{current_email}' was not managed.",
                p.accent("Notice:")
            ));
            self.add_account(None, false, None)?;
            let num = self
                .get_sequence_data()?
                .and_then(|d| d.get("activeAccountNumber").cloned())
                .unwrap_or(Value::Null);
            self.console.line(&format!(
                "It has been automatically added as Account-{}.",
                crate::pyjson::repr(&num)
            ));
            self.console.line(
                &p.dimmed("Please run the switch command again to switch to the next account."),
            );
            return Ok(None);
        }

        let data = self.get_sequence_data()?.unwrap_or_default();
        let sequence = sequence_of(&data);
        if sequence.len() < 2 {
            let msg = "Only one account is managed. Add more accounts to switch between.";
            if json_output {
                let to = Self::find_account_slot(&data, &current_email, &current_org)
                    .map(|n| account_ref(n.parse().ok(), &current_email));
                return Ok(Some(switch_noop(
                    label,
                    "only-one-account",
                    msg,
                    None,
                    to,
                    Vec::new(),
                )));
            }
            self.console.line(&p.dimmed(msg));
            return Ok(None);
        }

        let active_account = data
            .get("activeAccountNumber")
            .filter(|v| !v.is_null())
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            });
        // Where the user actually is (the live identity), else the recorded
        // slot: usage-aware switching never lands somewhere worse than this.
        let current_num = Self::find_account_slot(&data, &current_email, &current_org)
            .or_else(|| active_account.clone());
        let current_ref = current_num
            .as_ref()
            .map(|n| account_ref(n.parse().ok(), &current_email));
        let cur = current_num.clone().unwrap_or_else(|| "None".into());
        let noop = |reason: &str, message: String, warnings: Vec<String>| {
            Ok(Some(switch_noop(
                label,
                reason,
                &message,
                None,
                current_ref.clone(),
                warnings,
            )))
        };

        if strategy == Some("best") {
            let usage = self.usage_by_account()?;
            self.warn_inert_models(&usage, &models, json_output, &mut warnings);
            let (target, note) =
                self.select_best_switchable(current_num.as_deref(), &models, Some(&usage))?;
            if let Some(target) = target {
                let op = self.perform_switch(&target, !json_output, false, None)?;
                return Ok(json_output.then(|| Self::switch_result_from_op(op, label, warnings)));
            }
            let stay = |reason: &str, json_msg: String, text: String| -> Result<Option<Value>> {
                if json_output {
                    return noop(reason, json_msg, warnings.clone());
                }
                self.console.line(&p.dimmed(&text));
                Ok(None)
            };
            match note.as_str() {
                "current-unavailable" => {
                    let m =
                        format!("Current account usage is unavailable — staying on Account-{cur}.");
                    return stay(
                        "usage-unavailable",
                        m.clone(),
                        format!("{m} Run cswap --switch to rotate."),
                    );
                }
                "no-comparison" => {
                    let m = format!(
                        "No other account has usage data to compare — staying on Account-{cur}."
                    );
                    return stay(
                        "usage-unavailable",
                        m.clone(),
                        format!("{m} Run cswap --switch to rotate."),
                    );
                }
                "incomplete-comparison" => {
                    let m = format!(
                        "No account with known usage has more remaining quota; some usage is \
                         unavailable — staying on Account-{cur}."
                    );
                    return stay("usage-unavailable", m.clone(), m);
                }
                "stay" => {
                    if json_output {
                        return noop(
                            "already-best",
                            format!(
                                "Already on the account with the most remaining quota \
                                 (Account-{cur})."
                            ),
                            warnings,
                        );
                    }
                    self.console.line(&format!(
                        "{} (Account-{cur}).",
                        p.accent("Already on the account with the most remaining quota")
                    ));
                    return Ok(None);
                }
                "exhausted" => {
                    // With model limits the binding window may be a scoped one.
                    let limits = if models.is_empty() {
                        "5h/7d limit"
                    } else {
                        "usage limits"
                    };
                    let m =
                        format!("All accounts are at their {limits} — staying on Account-{cur}.");
                    if json_output {
                        return noop("candidates-exhausted", m, warnings);
                    }
                    self.console.warning(&m);
                    return Ok(None);
                }
                // "none": rotation below reports the lack of targets.
                _ => {}
            }
        }

        // The rotation. The active slot is never checked: perform_switch
        // captures live state into its backup first. Usage-aware rotation
        // anchors on the live account so it never lands a no-op on the slot
        // already in use when the live login drifted from the recorded one;
        // plain rotation anchors on the recorded slot.
        let anchor = if strategy == Some("next-available") {
            current_num.clone()
        } else {
            active_account.clone()
        };
        let index_of = |n: &Option<String>| {
            n.as_ref()
                .and_then(|n| n.parse::<i64>().ok())
                .and_then(|n| {
                    sequence
                        .iter()
                        .position(|s| s.parse::<i64>().ok() == Some(n))
                })
        };
        let current_index = index_of(&anchor)
            .or_else(|| index_of(&active_account))
            .unwrap_or(0);

        let next_available = strategy == Some("next-available");
        let usage: UsageByAccount = if next_available {
            let u = self.usage_by_account()?;
            self.warn_inert_models(&u, &models, json_output, &mut warnings);
            u
        } else {
            UsageByAccount::new()
        };

        let mut next_account: Option<String> = None;
        let mut skipped_exhausted: Vec<String> = Vec::new();
        let mut fallbacks: Vec<String> = Vec::new();
        for offset in 1..sequence.len() {
            let candidate = sequence[(current_index + offset) % sequence.len()].clone();
            match self.rotation_skip(&data, &candidate, next_available, &models, &usage, true)? {
                Some(Skip::Fallback) => fallbacks.push(candidate),
                Some(Skip::Exhausted) => {
                    self.note_exhausted(&candidate, &models, &usage, json_output, &mut warnings);
                    skipped_exhausted.push(candidate);
                }
                Some(Skip::Broken) => {
                    self.note_broken(&data, &candidate, json_output, &mut warnings)
                }
                None => {
                    next_account = Some(candidate);
                    break;
                }
            }
        }

        // No primary target: the fallback accounts. When the primaries were
        // only at their limit, a current account still under its own line
        // stays where it is.
        if next_account.is_none() && !fallbacks.is_empty() {
            let current_over = current_num.as_deref().is_some_and(|c| {
                Self::fallback_from_data(&data, c) || self.over_its_line(&data, c, &models, &usage)
            });
            if skipped_exhausted.is_empty() || current_over {
                for candidate in &fallbacks {
                    match self.rotation_skip(
                        &data,
                        candidate,
                        next_available,
                        &models,
                        &usage,
                        false,
                    )? {
                        Some(Skip::Exhausted) => {
                            self.note_exhausted(
                                candidate,
                                &models,
                                &usage,
                                json_output,
                                &mut warnings,
                            );
                            skipped_exhausted.push(candidate.clone());
                        }
                        Some(_) => {}
                        None => {
                            next_account = Some(candidate.clone());
                            break;
                        }
                    }
                }
                if let Some(target) = &next_account {
                    let msg =
                        format!("No primary account is available; using fallback Account-{target}");
                    if json_output {
                        warnings.push(msg);
                    } else {
                        self.console.line(&p.dimmed(&msg));
                    }
                }
            }
        }

        // Every target is at its limit: switching onto an exhausted account
        // would not help, so stay.
        if next_account.is_none() && !skipped_exhausted.is_empty() {
            let limits = if models.is_empty() {
                "5h/7d limit"
            } else {
                "usage limits"
            };
            let m = format!("All other accounts are at their {limits} — staying on Account-{cur}.");
            if json_output {
                return noop("candidates-exhausted", m, warnings);
            }
            self.console.warning(&m);
            return Ok(None);
        }
        let Some(next_account) = next_account else {
            if json_output {
                return noop(
                    "no-valid-target",
                    "No other accounts have valid stored credentials/config.".into(),
                    warnings,
                );
            }
            self.console.line(&p.dimmed(
                "No other accounts have valid stored credentials/config.\nRe-add a skipped slot \
                 with: cswap --add-account --slot <number>",
            ));
            return Ok(None);
        };

        // A rotation anchored on a drifted activeAccountNumber can land on
        // the slot already in use (issue #79's hazard). Only a no-op when the
        // live credential matches the slot's backup or the divergence cannot
        // be classified; a resolved divergence goes on so perform_switch can
        // reconcile it.
        let mut provenance: Option<Provenance> = None;
        if Some(&next_account) == current_num.as_ref() {
            match self.self_switch_action(&next_account, &current_email) {
                SelfSwitch::Reconcile(p) => provenance = Some(p),
                SelfSwitch::Noop | SelfSwitch::NoopDiverged => {
                    let m = format!("Already on Account-{next_account} ({current_email})");
                    if json_output {
                        return Ok(Some(switch_noop(
                            label,
                            "already-active",
                            &m,
                            current_ref.clone(),
                            current_ref.clone(),
                            warnings,
                        )));
                    }
                    self.console.line(&format!(
                        "{} Account-{next_account} ({current_email})",
                        p.accent("Already on")
                    ));
                    return Ok(None);
                }
            }
        }

        let op = self.perform_switch(&next_account, !json_output, false, provenance)?;
        Ok(json_output.then(|| Self::switch_result_from_op(op, label, warnings)))
    }

    /// Whether a rotation candidate is passed over, and why. `first_pass`
    /// remembers fallback accounts instead of taking them.
    fn rotation_skip(
        &self,
        data: &SequenceData,
        candidate: &str,
        next_available: bool,
        models: &[&str],
        usage: &UsageByAccount,
        first_pass: bool,
    ) -> Result<Option<Skip>> {
        if Self::disabled_from_data(data, candidate) || !self.account_is_switchable(candidate)? {
            return Ok(Some(Skip::Broken));
        }
        if first_pass && Self::fallback_from_data(data, candidate) {
            return Ok(Some(Skip::Fallback));
        }
        if next_available
            && let Some(h) =
                oauth::account_headroom(usage.get(candidate).and_then(Option::as_ref), models)
            && h <= 0.0
        {
            return Ok(Some(Skip::Exhausted));
        }
        Ok(None)
    }

    /// Report a disabled or broken rotation candidate.
    fn note_broken(
        &self,
        data: &SequenceData,
        candidate: &str,
        json_output: bool,
        warnings: &mut Vec<String>,
    ) {
        if Self::disabled_from_data(data, candidate) {
            let m = format!("Account-{candidate} (disabled)");
            self.note_skip(json_output, warnings, format!("Skipped {m}"), m);
        } else {
            self.note_skip(
                json_output,
                warnings,
                format!("Skipped Account-{candidate} (no stored credentials/config)"),
                format!(
                    "Account-{candidate} (no stored credentials/config, re-add with cswap \
                     --add-account --slot {candidate})"
                ),
            );
        }
    }

    /// Report a candidate at its limit, naming what binds when model limits
    /// are in play ("Fable", "5h/Fable", ...) so a configured skip is never
    /// mysterious.
    fn note_exhausted(
        &self,
        candidate: &str,
        models: &[&str],
        usage: &UsageByAccount,
        json_output: bool,
        warnings: &mut Vec<String>,
    ) {
        let mut label = "5h/7d".to_owned();
        if !models.is_empty() {
            let at: Vec<String> =
                oauth::relevant_windows(usage.get(candidate).and_then(Option::as_ref), models)
                    .into_iter()
                    .filter(|w| w.pct >= 100.0)
                    .map(|w| w.label)
                    .collect();
            if !at.is_empty() {
                label = at.join("/");
            }
        }
        let m = format!("Account-{candidate} (at {label} limit)");
        self.note_skip(json_output, warnings, format!("Skipped {m}"), m);
    }

    /// The fresh-machine path: no live Claude login, but managed accounts
    /// (e.g. right after an import). Activates the recorded active slot, or
    /// the first in the rotation, walking on when that one is disabled or has
    /// no stored login. A fallback account is passed over as the preferred
    /// slot while another usable slot exists.
    fn switch_fresh_machine(
        &self,
        label: &str,
        json_output: bool,
        mut warnings: Vec<String>,
    ) -> Result<Option<Value>> {
        let data = self.get_sequence_data()?.unwrap_or_default();
        let sequence = sequence_of(&data);
        let preferred = data
            .get("activeAccountNumber")
            .filter(|v| crate::oauth::truthy(v))
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .or_else(|| sequence.first().cloned());
        let Some(mut target) = preferred else {
            return Err(Error::Config("No accounts are managed yet".into()));
        };
        let usable = |n: &str| -> Result<bool> {
            Ok(!Self::disabled_from_data(&data, n) && self.account_is_switchable(n)?)
        };
        let primary = |n: &str| !Self::fallback_from_data(&data, n);

        let target_disabled = Self::disabled_from_data(&data, &target);
        if target_disabled || !self.account_is_switchable(&target)? {
            let (reason, console_reason) = if target_disabled {
                ("(disabled)".to_owned(), "(disabled)".to_owned())
            } else {
                (
                    "(no stored credentials/config)".to_owned(),
                    format!(
                        "(no stored credentials/config, re-add with cswap --add-account --slot \
                         {target})"
                    ),
                )
            };
            self.note_skip(
                json_output,
                &mut warnings,
                format!("Skipped Account-{target} {reason}"),
                format!("Account-{target} {console_reason}"),
            );
            // Primaries first, then fallback accounts.
            let mut found = None;
            for want_primary in [true, false] {
                for n in &sequence {
                    if *n != target && primary(n) == want_primary && usable(n)? {
                        found = Some(n.clone());
                        break;
                    }
                }
                if found.is_some() {
                    break;
                }
            }
            let Some(found) = found else {
                let mut any = false;
                for n in &sequence {
                    if self.account_is_switchable(n)? {
                        any = true;
                        break;
                    }
                }
                if any {
                    return Err(Error::Config(
                        "No accounts remain in rotation. Re-enable one with: cswap enable \
                         <num|email>"
                            .into(),
                    ));
                }
                return Err(Error::Config(
                    "No managed accounts have valid stored credentials/config. Re-add a slot \
                     with: cswap --add-account --slot <number>"
                        .into(),
                ));
            };
            target = found;
        } else if !primary(&target) {
            let mut other = None;
            for n in &sequence {
                if *n != target && primary(n) && usable(n)? {
                    other = Some(n.clone());
                    break;
                }
            }
            if let Some(other) = other {
                let m = format!("Account-{target} (fallback)");
                self.note_skip(json_output, &mut warnings, format!("Skipped {m}"), m);
                target = other;
            }
        }
        let op = self.perform_switch(&target, !json_output, false, None)?;
        Ok(json_output.then(|| Self::switch_result_from_op(op, label, warnings)))
    }

    /// Switch to a specific account (number, email or alias). Fallback
    /// accounts are valid targets.
    ///
    /// `force` activates the target's stored login directly, skipping both
    /// the already-active no-op and the backup of the live login: the
    /// recovery path for a live login gone stale (e.g. after an import).
    ///
    /// An email matching several slots asks which one, except in JSON mode,
    /// which never prompts: the resolver's error lists the slots instead.
    pub fn switch_to(
        &self,
        identifier: &str,
        json_output: bool,
        force: bool,
    ) -> Result<Option<Value>> {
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
            if !json_output && !is_alias {
                let data = self.get_sequence_data()?.unwrap_or_default();
                let matches: Vec<String> = accounts_of(&data)
                    .into_iter()
                    .flatten()
                    .filter(|(_, a)| {
                        a.get("email").and_then(Value::as_str) == Some(identifier.as_str())
                    })
                    .map(|(n, _)| n.clone())
                    .collect();
                if matches.len() > 1 {
                    self.console
                        .line(&format!("Multiple accounts found for '{identifier}':"));
                    for num in &matches {
                        let org = record_of(&data, num)
                            .map(|r| str_field(r, "organizationName"))
                            .unwrap_or_default();
                        let tag = Self::display_tag(org);
                        self.console.line(&format!(
                            "  {num}: {identifier} {}",
                            p.muted(&format!("[{tag}]"))
                        ));
                    }
                    let choice = self
                        .console
                        .prompt("Enter account number to switch to: ")
                        .unwrap_or_default()
                        .trim()
                        .to_owned();
                    if !is_digits(&choice) || !matches.contains(&choice) {
                        self.console.line(&p.dimmed("Cancelled"));
                        return Ok(None);
                    }
                    identifier = choice;
                }
            }
        }

        let Some(target) = self.resolve_account_identifier(&identifier)? else {
            return Err(Error::AccountNotFound(format!(
                "No account found with identifier: {identifier}"
            )));
        };
        let data = self.get_sequence_data()?.unwrap_or_default();
        if !accounts_of(&data).is_some_and(|a| a.contains_key(&target)) {
            return Err(Error::AccountNotFound(format!(
                "Account-{target} does not exist"
            )));
        }

        // A no-op before anything mutates (issue #79): a self-switch would
        // back the live login up into the target slot (destroying a freshly
        // imported backup with a possibly stale login) and read it straight
        // back. --force skips this on purpose. Provenance-aware (issue #117):
        // a resolved divergence goes on so perform_switch can reconcile it.
        let mut provenance: Option<Provenance> = None;
        if !force
            && !data.is_empty()
            && let Some((email, org)) = self.get_current_account()
            && Self::find_account_slot(&data, &email, &org).as_deref() == Some(target.as_str())
        {
            match self.self_switch_action(&target, &email) {
                SelfSwitch::Reconcile(p) => provenance = Some(p),
                SelfSwitch::Noop | SelfSwitch::NoopDiverged => {
                    let email = record_of(&data, &target)
                        .map(|r| str_field(r, "email").to_owned())
                        .unwrap_or_default();
                    let r = account_ref(target.parse().ok(), &email);
                    if !json_output {
                        self.console.line(&format!(
                            "{} Account-{target} ({email})",
                            p.accent("Already on")
                        ));
                        self.console.line(&p.dimmed(&format!(
                            "To rewrite the live login from the stored backup (e.g. after \
                             --import), run: cswap --switch-to {target} --force"
                        )));
                        return Ok(None);
                    }
                    return Ok(Some(switch_noop(
                        "direct",
                        "already-active",
                        &format!("Already on Account-{target} ({email})"),
                        Some(r.clone()),
                        Some(r),
                        Vec::new(),
                    )));
                }
            }
        }

        let op = self.perform_switch(&target, !json_output, force, provenance)?;
        if !json_output {
            return Ok(None);
        }
        let mut result = Self::switch_result_from_op(op, "direct", Vec::new());
        // A forced self-activation really rewrote the live login from the
        // stored backup: "already-active" would misdescribe that. A
        // cross-slot force stays "switched".
        if force && result["switched"] == Value::Bool(false) {
            let to = result["to"].clone();
            result["reason"] = "activated".into();
            result["message"] = format!(
                "Activated Account-{} ({}) from stored backup",
                crate::pyjson::repr(&to["number"]),
                to["email"].as_str().unwrap_or_default()
            )
            .into();
        }
        Ok(Some(result))
    }
}
