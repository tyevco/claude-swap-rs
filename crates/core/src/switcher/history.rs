//! The switch history's switcher side: the trigger a switch records, the
//! record [`Switcher::perform_switch`] appends, and the fallback usage report
//! over the history ([`crate::switch_history`]). Rust only.

use std::thread;

use serde_json::Value;

use super::Switcher;
use crate::Result;
use crate::switch_history::{
    self, FallbackReport, MANUAL_TRIGGER, ReportInput, SwitchRecord, local_day_start,
};

/// `(number, email)` of an [`crate::json_output::account_ref`]; `None` for null.
fn ref_parts(r: &Value) -> Option<(String, String)> {
    let number = match r.get("number")? {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => return None,
    };
    let email = r
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Some((number, email))
}

impl Switcher {
    /// Run `f` with `trigger` (and `detail`) as the reason any switch it
    /// makes on this thread records. The auto-switch engine names its
    /// trigger this way; a switch made outside it records `manual`.
    pub fn with_switch_reason<R>(
        &self,
        trigger: &str,
        detail: Option<String>,
        f: impl FnOnce() -> R,
    ) -> R {
        let id = thread::current().id();
        let previous = self
            .switch_reasons
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, (trigger.to_owned(), detail));
        let out = f();
        let mut reasons = self
            .switch_reasons
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match previous {
            Some(p) => reasons.insert(id, p),
            None => reasons.remove(&id),
        };
        out
    }

    fn switch_reason(&self) -> (String, Option<String>) {
        self.switch_reasons
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&thread::current().id())
            .cloned()
            .unwrap_or_else(|| (MANUAL_TRIGGER.to_owned(), None))
    }

    /// Append a landed switch to the history. Called with no lock held; a
    /// failure is logged and never fails the switch.
    pub(crate) fn record_switch(&self, op: &super::SwitchOp) {
        let Some((to, to_email)) = ref_parts(&op.to) else {
            return;
        };
        let from = ref_parts(&op.from);
        if from.as_ref().is_some_and(|(n, _)| *n == to) {
            return;
        }
        let data = match self.get_sequence_data() {
            Ok(d) => d.unwrap_or_default(),
            Err(e) => {
                log::warn!("Switch history not recorded: {e}");
                return;
            }
        };
        let (trigger, detail) = self.switch_reason();
        let record = SwitchRecord {
            ts: self.now(),
            from_fallback: from
                .as_ref()
                .is_some_and(|(n, _)| Self::fallback_from_data(&data, n)),
            to_fallback: Self::fallback_from_data(&data, &to),
            from: from.as_ref().map(|(n, _)| n.clone()),
            from_email: from.map(|(_, e)| e),
            to,
            to_email,
            trigger,
            detail,
        };
        if let Err(e) = switch_history::append(&self.env, &self.backup_dir, &record) {
            log::warn!("Switch history not recorded: {e}");
        }
    }

    /// The fallback usage report, with `active` the active managed slot.
    /// `None` when no account is marked fallback. Reads `sequence.json`, the
    /// history and the reset file only: no lock, no network.
    pub fn fallback_report(&self, active: Option<&str>) -> Result<Option<FallbackReport>> {
        let fallbacks = self.fallback_account_numbers()?;
        if fallbacks.is_empty() {
            return Ok(None);
        }
        Ok(Some(self.fallback_report_over(active, &fallbacks)))
    }

    /// [`Switcher::fallback_report`] whether or not an account is marked
    /// fallback (the history may predate unmarking it).
    pub fn fallback_report_over(
        &self,
        active: Option<&str>,
        fallbacks: &[String],
    ) -> FallbackReport {
        let records = switch_history::read(&self.backup_dir);
        let now = self.now();
        switch_history::compute(ReportInput {
            records: &records,
            now,
            day_start: local_day_start(now),
            active_fallback: active.filter(|n| fallbacks.iter().any(|f| f == n)),
            reset_at: switch_history::reset_at(&self.backup_dir),
        })
    }

    /// [`Switcher::fallback_report`] for the account Claude Code is signed
    /// in as.
    pub fn current_fallback_report(&self) -> Result<Option<FallbackReport>> {
        let active = self.current_account_number()?;
        self.fallback_report(active.as_deref())
    }
}
