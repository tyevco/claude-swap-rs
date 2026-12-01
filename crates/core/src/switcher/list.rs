//! `cswap list` and `cswap status`, and the first-run prompt. Ports
//! `list_accounts`, `_active_account_usage`, `_build_status_payload`,
//! `status` and `_first_run_setup`.

use std::collections::BTreeSet;

use serde_json::Value;

use super::format::{plan_marker, usage_entry_lines};
use super::roster::{accounts_of, record_of, str_field};
use super::{AccountInfoRow, Switcher};
use crate::json_output::{
    ManagedStatus, empty_list_payload, status_payload_managed, status_payload_no_active,
    status_payload_unmanaged,
};
use crate::printer::{abbreviate_path, entrypoint_label, ide_short_name};
use crate::process_detection::get_running_instances;
use crate::settings::load_ui_settings;
use crate::usage_store::UsageEntry;
use crate::{Result, oauth};

impl Switcher {
    /// List every managed account.
    ///
    /// With `json_output`, returns the schema-v1 payload and prints nothing;
    /// otherwise prints the human view and returns `None`. `fetch` restricts
    /// which accounts *may* be fetched this pass (the watch view's adaptive
    /// set); `None`, the CLI default, leaves every stale account eligible.
    ///
    /// With no `sequence.json` the JSON mode answers an empty list (it must
    /// never prompt) and the human view runs the first-run setup.
    ///
    /// Safety copies (unclaimed credentials) are deliberately not shown in
    /// the human view: nobody can act on them (recovery is always a sign-in),
    /// and with nothing collecting them a one-time event would nag forever.
    /// They stay in the JSON payload and the log.
    pub fn list_accounts(
        &self,
        show_token_status: bool,
        json_output: bool,
        fetch: Option<&BTreeSet<String>>,
    ) -> Result<Option<Value>> {
        let p = &self.console.printer;
        if !self.sequence_file.exists() {
            if json_output {
                return Ok(Some(empty_list_payload()));
            }
            self.console.line(&p.dimmed("No accounts are managed yet."));
            self.first_run_setup()?;
            return Ok(None);
        }

        let accounts_info = self.build_accounts_info()?;
        let entries = self.collect_usage_entries(&accounts_info, fetch, false)?;
        let plans = self.plans_for_pass(&accounts_info, fetch)?;

        if json_output {
            let mut payload = self.build_list_payload(&accounts_info, &entries, Some(&plans))?;
            let active = accounts_info
                .iter()
                .rev()
                .find(|r| r.is_active)
                .map(|r| r.number.to_string());
            self.insert_fallback_summary(&mut payload, active.as_deref())?;
            return Ok(Some(Value::Object(payload)));
        }

        let seq = self.get_sequence_data()?.unwrap_or_default();
        let tag_mode = load_ui_settings(&self.backup_dir).org_tag;
        let emails: Vec<&str> = accounts_info.iter().map(|r| r.email.as_str()).collect();
        let empty = UsageEntry::default();
        let now = self.now();
        self.console.line(&p.bolded("Accounts:"));
        for (i, row) in accounts_info.iter().enumerate() {
            let num = row.number.to_string();
            let tag = self.tag_suffix(&tag_mode, &emails, &row.email, &row.org_name);
            let label = if row.alias.is_empty() {
                row.email.clone()
            } else {
                format!("{} ({})", p.accent(&row.alias), row.email)
            };
            let mut markers = String::new();
            if row.is_active {
                markers.push_str(&format!(" {}", p.bold_accent("(active)")));
            }
            if Self::disabled_from_data(&seq, &num) {
                markers.push_str(&format!(" {}", p.muted("(disabled)")));
            }
            if Self::fallback_from_data(&seq, &num) {
                markers.push_str(&format!(" {}", p.muted("(fallback)")));
            }
            markers.push_str(&plan_marker(&self.env, p, plans.get(&num), now));
            self.console
                .line(&format!("  {num}: {label}{tag}{markers}"));
            let login_expires_at = oauth::login_expires_at_epoch(&row.credentials);
            let entry = entries.get(&num).unwrap_or(&empty);
            for line in usage_entry_lines(&self.env, p, entry, login_expires_at, Some(&num)) {
                self.console.line(&format!("     {line}"));
            }
            if show_token_status {
                for line in self.token_status_lines(row) {
                    self.console
                        .line(&format!("     {} {}", p.dimmed("•"), p.muted(&line)));
                }
            }
            if i + 1 < accounts_info.len() {
                self.console.line("");
            }
        }

        let dup_warnings = self.duplicate_account_warnings(&accounts_info)?;
        let lockstep_warnings = self.lockstep_usage_warnings(&accounts_info, &entries);
        if !dup_warnings.is_empty() || !lockstep_warnings.is_empty() {
            self.console.line("");
            for msg in dup_warnings.iter().chain(&lockstep_warnings) {
                self.console.warning(msg);
            }
        }

        self.print_running_instances();
        Ok(None)
    }

    /// The "Running instances" block of `list`: Claude Code sessions and IDE
    /// windows, one line per (label, folder) in first-seen order.
    fn print_running_instances(&self) {
        let p = &self.console.printer;
        let (sessions, ides) = get_running_instances(&self.env, None);
        if sessions.is_empty() && ides.is_empty() {
            return;
        }
        // (label, folder) -> (sessions, ide windows), in insertion order.
        let mut groups: Vec<((String, String), (usize, usize))> = Vec::new();
        let mut bump = |key: (String, String), session: bool| {
            let idx = match groups.iter().position(|(k, _)| *k == key) {
                Some(i) => i,
                None => {
                    groups.push((key, (0, 0)));
                    groups.len() - 1
                }
            };
            if session {
                groups[idx].1.0 += 1;
            } else {
                groups[idx].1.1 += 1;
            }
        };
        for s in &sessions {
            let key = (
                entrypoint_label(&s.entrypoint).to_owned(),
                abbreviate_path(&self.env, &s.cwd),
            );
            bump(key, true);
        }
        for ide in &ides {
            let name = ide_short_name(&ide.ide_name).to_owned();
            for folder in &ide.workspace_folders {
                bump((name.clone(), abbreviate_path(&self.env, folder)), false);
            }
        }
        self.console.line("");
        self.console.line(&p.bolded("Running instances:"));
        for ((label, cwd), (s, ide)) in &groups {
            let mut parts = Vec::new();
            if *s > 0 {
                parts.push(format!("{s} session{}", if *s > 1 { "s" } else { "" }));
            }
            if *ide > 0 {
                parts.push("IDE".to_owned());
            }
            self.console.line(&format!(
                "  {} {}   {}  {}",
                p.dimmed("●"),
                p.muted(label),
                p.muted(cwd),
                p.dimmed(&format!("({})", parts.join(", ")))
            ));
        }
    }

    /// The store-backed usage entry and login expiry of just the active
    /// account.
    ///
    /// Builds a single-account row instead of the whole list (`status`
    /// touches one slot) and runs it through the shared collector, so
    /// freshness, backoff, claims and the shared `cache/usage.json` behave
    /// exactly as in `list`.
    fn active_account_usage(
        &self,
        account_num: &str,
        current_email: &str,
        org_uuid: &str,
    ) -> Result<(UsageEntry, Option<f64>)> {
        let active = self.read_active_credentials();
        let creds = active.value.clone().unwrap_or_default();
        self.record_active_verdict(Some(active));
        let info = AccountInfoRow {
            number: account_num.parse().unwrap_or_default(),
            email: current_email.to_owned(),
            org_name: String::new(),
            org_uuid: org_uuid.to_owned(),
            is_active: true,
            credentials: creds.clone(),
            alias: String::new(),
        };
        let entry = self
            .collect_usage_entries(&[info], None, false)?
            .remove(account_num)
            .unwrap_or_default();
        Ok((entry, oauth::login_expires_at_epoch(&creds)))
    }

    /// The additive `fallback` object of `list --json` and `status --json`
    /// (see [`crate::switch_history::summary_json`]), present only while an
    /// account is marked fallback.
    fn insert_fallback_summary(
        &self,
        payload: &mut serde_json::Map<String, Value>,
        active: Option<&str>,
    ) -> Result<()> {
        if let Some(report) = self.fallback_report(active)? {
            payload.insert(
                "fallback".into(),
                crate::switch_history::summary_json(&report),
            );
        }
        Ok(())
    }

    /// The `status --json` payload, with the `fallback` summary.
    fn build_status_payload(&self) -> Result<Value> {
        let (mut payload, active) = self.build_status_payload_base()?;
        if let Value::Object(map) = &mut payload {
            self.insert_fallback_summary(map, active.as_deref())?;
        }
        Ok(payload)
    }

    /// The `status --json` payload: no active account, an unmanaged one, or
    /// a managed one with its usage; and the active managed slot.
    fn build_status_payload_base(&self) -> Result<(Value, Option<String>)> {
        let Some((current_email, current_org)) = self.get_current_account() else {
            return Ok((status_payload_no_active(), None));
        };
        let Some(data) = self.get_sequence_data_migrated()?.filter(|d| !d.is_empty()) else {
            return Ok((status_payload_unmanaged(&current_email), None));
        };
        let Some(account_num) = Self::find_account_slot(&data, &current_email, &current_org) else {
            return Ok((status_payload_unmanaged(&current_email), None));
        };
        let empty = serde_json::Map::new();
        let acct = accounts_of(&data)
            .and_then(|a| a.get(&account_num))
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let org_uuid = str_field(acct, "organizationUuid");
        let (entry, _) = self.active_account_usage(&account_num, &current_email, org_uuid)?;
        let payload = status_payload_managed(
            &ManagedStatus {
                number: account_num.parse().unwrap_or_default(),
                email: &current_email,
                org_name: str_field(acct, "organizationName"),
                org_uuid,
                alias: str_field(acct, "alias"),
                entry: &entry,
                total_managed_accounts: accounts_of(&data).map_or(0, |a| a.len()),
            },
            self.env.clock.now(),
        );
        Ok((payload, Some(account_num)))
    }

    /// Show the current account, or return the schema-v1 payload with
    /// `json_output`.
    pub fn status(&self, json_output: bool) -> Result<Option<Value>> {
        if json_output {
            return self.build_status_payload().map(Some);
        }
        let p = &self.console.printer;
        let Some((current_email, current_org)) = self.get_current_account() else {
            self.console.line(&format!(
                "{} {}",
                p.bolded("Status:"),
                p.dimmed("No active Claude account")
            ));
            return Ok(None);
        };
        let not_managed = || {
            self.console.line(&format!(
                "{} {current_email} {}",
                p.bolded("Status:"),
                p.dimmed("(not managed)")
            ));
        };
        let Some(data) = self.get_sequence_data_migrated()?.filter(|d| !d.is_empty()) else {
            not_managed();
            return Ok(None);
        };
        let Some(account_num) = Self::find_account_slot(&data, &current_email, &current_org) else {
            not_managed();
            return Ok(None);
        };
        let org_name = record_of(&data, &account_num)
            .map(|r| str_field(r, "organizationName"))
            .unwrap_or_default();
        let accounts = accounts_of(&data);
        let emails: Vec<&str> = accounts
            .map(|a| {
                a.values()
                    .map(|v| v.get("email").and_then(Value::as_str).unwrap_or_default())
                    .collect()
            })
            .unwrap_or_default();
        let tag = self.tag_suffix(
            &load_ui_settings(&self.backup_dir).org_tag,
            &emails,
            &current_email,
            org_name,
        );
        let total = accounts.map_or(0, |a| a.len());
        self.console.line(&format!(
            "{} {} ({current_email}{tag})",
            p.bolded("Status:"),
            p.accent(&format!("Account-{account_num}"))
        ));
        self.console.line(&format!(
            "  {}",
            p.dimmed(&format!("Total managed accounts: {total}"))
        ));
        let (entry, login_expires_at) =
            self.active_account_usage(&account_num, &current_email, &current_org)?;
        for line in usage_entry_lines(&self.env, p, &entry, login_expires_at, Some(&account_num)) {
            self.console.line(&format!("  {line}"));
        }
        Ok(None)
    }

    /// The first-run prompt: offer to add the account Claude Code is signed
    /// in as. An empty answer is yes; end of input is no.
    pub fn first_run_setup(&self) -> Result<()> {
        let p = &self.console.printer;
        let Some((current_email, _)) = self.get_current_account() else {
            self.console
                .line(&p.dimmed("No active Claude account found. Please log in first."));
            return Ok(());
        };
        let response = self
            .console
            .prompt(&format!(
                "No managed accounts found. Add current account ({current_email}) to managed \
                 list? [Y/n] "
            ))
            .unwrap_or_else(|| "n".to_owned());
        if response.to_lowercase() == "n" {
            self.console
                .line(&p.dimmed("Setup cancelled. You can run 'cswap --add-account' later."));
            return Ok(());
        }
        self.add_account(None, false, None)
    }
}
