//! Decisions and reports over one collect pass: the `best` strategy's target
//! (with fallback accounts), the `--model` typo guard, the duplicate and
//! lockstep account warnings, and the `list --json` payload. Ports
//! `_warn_inert_models`, `_select_best_switchable`,
//! `_duplicate_account_warnings`, `_lockstep_usage_warnings` and
//! `_build_list_payload`.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{Map, Value};

use super::roster::{SequenceData, accounts_of, sequence_of, str_field};
use super::{AccountInfoRow, LOCKSTEP_RESET_TOLERANCE_S, Switcher};
use crate::Result;
use crate::json_output::{AccountRow, SCHEMA_VERSION, account_row};
use crate::lines::binding_window;
use crate::oauth::{self, account_headroom, credential_fingerprint};
use crate::poll_policy::parse_reset_ts;
use crate::usage_store::{Decision, UsageEntry};

/// Usage per account number, as [`Switcher::usage_by_account`] returns it.
pub type UsageByAccount = BTreeMap<String, Option<Value>>;

/// The `best` strategy's comparison of `current` against `candidates` (in
/// rotation order): the target, or why it stays (see
/// [`Switcher::select_best_switchable`]).
fn rank<S: AsRef<str>>(
    current: Option<&str>,
    candidates: &[String],
    models: &[S],
    usage: &UsageByAccount,
) -> (Option<String>, &'static str) {
    if candidates.is_empty() {
        return (None, "none");
    }
    let of = |num: &str| usage.get(num).and_then(Option::as_ref);
    let Some(current_headroom) = account_headroom(current.and_then(of), models) else {
        // Where the user is cannot be measured, so no target can be proven
        // better. Stay rather than risk moving onto a worse account.
        return (None, "current-unavailable");
    };
    let scored: Vec<(Option<f64>, &String)> = candidates
        .iter()
        .map(|n| (account_headroom(of(n), models), n))
        .collect();
    // The first maximal element: ties resolve to the earliest slot.
    let mut best: Option<(f64, &String)> = None;
    for (h, n) in &scored {
        if let Some(h) = h
            && best.is_none_or(|(b, _)| *h > b)
        {
            best = Some((*h, n));
        }
    }
    let Some((best_headroom, best_num)) = best else {
        return (None, "no-comparison");
    };
    if best_headroom > current_headroom {
        return (Some(best_num.clone()), "");
    }
    // Current is at least as good as every account measured. Only claim
    // "all exhausted" when every candidate's usage is known.
    if scored.iter().any(|(h, _)| h.is_none()) {
        return (None, "incomplete-comparison");
    }
    if current_headroom <= 0.0 {
        return (None, "exhausted");
    }
    (None, "stay")
}

impl Switcher {
    /// One-shot typo guard for `--model` on the manual strategies: a
    /// configured name no account reports gates nothing while looking active.
    /// Only claimed when every account's usage is readable (an unreadable one
    /// could carry the window). The warning goes to `warnings` in JSON mode,
    /// else to the console.
    pub fn warn_inert_models<S: AsRef<str>>(
        &self,
        usage: &UsageByAccount,
        models: &[S],
        json_output: bool,
        warnings: &mut Vec<String>,
    ) {
        let mut wanted: Vec<(String, &str)> = Vec::new();
        for m in models {
            let low = m.as_ref().to_lowercase();
            if low == "all" {
                continue;
            }
            // A later spelling of the same name replaces the earlier one in
            // place, as a dict comprehension does.
            match wanted.iter_mut().find(|(l, _)| *l == low) {
                Some(slot) => slot.1 = m.as_ref(),
                None => wanted.push((low, m.as_ref())),
            }
        }
        if wanted.is_empty() || usage.is_empty() {
            return;
        }
        if usage.values().any(|v| !matches!(v, Some(Value::Object(_)))) {
            return;
        }
        let seen: HashSet<String> = usage
            .values()
            .filter_map(|v| v.as_ref()?.get("scoped")?.as_array())
            .flatten()
            .filter_map(|s| s.get("name")?.as_str().map(str::to_lowercase))
            .collect();
        let missing: Vec<&str> = wanted
            .iter()
            .filter(|(low, _)| !seen.contains(low))
            .map(|(_, name)| *name)
            .collect();
        if missing.is_empty() {
            return;
        }
        let msg = format!(
            "model(s) {} match no account's usage windows (typo?)",
            missing.join(", ")
        );
        if json_output {
            warnings.push(msg);
        } else {
            self.console.warning(&msg);
        }
    }

    /// Whether `num`'s usage is at or over its own switch line (its
    /// per-account threshold, else the global one; the weekly line for the
    /// weekly windows). Unknown usage is not over.
    pub(crate) fn over_its_line<S: AsRef<str>>(
        &self,
        data: &SequenceData,
        num: &str,
        models: &[S],
        usage: &UsageByAccount,
    ) -> bool {
        let inputs = self.poll_policy_inputs();
        let threshold = Self::policy_from_data(data, num)
            .threshold
            .unwrap_or(inputs.threshold);
        let windows = oauth::relevant_windows(usage.get(num).and_then(Option::as_ref), models);
        binding_window(&windows, threshold, inputs.weekly_threshold, None).is_some_and(|b| b.over())
    }

    /// Decide the `best` strategy's target relative to the current account.
    ///
    /// Compares the rate-limit headroom of every *other* switchable, enabled
    /// account against the current one and only recommends a switch it can
    /// *prove* lands on strictly more headroom. When a switch cannot be
    /// proven beneficial it stays; a bare `cswap switch` still forces a plain
    /// rotation. `models` folds the named per-model windows into every
    /// comparison ([`oauth::account_headroom`]). Returns `(target, note)`:
    ///
    /// - `(Some(num), "")`: switch to `num`
    /// - `(None, "current-unavailable")`: the current account's usage is
    ///   unknown, so nothing can be compared
    /// - `(None, "no-comparison")`: no other account has known usage
    /// - `(None, "incomplete-comparison")`: current is best among the
    ///   measured accounts, but some candidate is unknown
    /// - `(None, "stay")`: current provably has the most headroom
    /// - `(None, "exhausted")`: current is best and every account is at its
    ///   limit
    /// - `(None, "none")`: no other switchable account exists
    ///
    /// Ties resolve in favour of staying.
    ///
    /// Fallback accounts are compared only when the primaries cannot help:
    /// the first pass ranks the primaries alone, and when it finds none,
    /// finds them all exhausted, or says "stay" while the current account is
    /// over its own line, the fallback accounts are ranked the same way. A
    /// current account that IS a fallback is left for any primary with
    /// headroom (> 0), most headroom first, without the strictly-more test:
    /// a fallback is where the rotation waits, not where it stays.
    ///
    /// `usage` is collected when `None`. Never fails on network failure.
    pub fn select_best_switchable<S: AsRef<str>>(
        &self,
        current_num: Option<&str>,
        models: &[S],
        usage: Option<&UsageByAccount>,
    ) -> Result<(Option<String>, String)> {
        let data = self.get_sequence_data()?.unwrap_or_default();
        let mut primaries = Vec::new();
        let mut fallbacks = Vec::new();
        for n in sequence_of(&data) {
            if Some(n.as_str()) == current_num
                || !self.account_is_switchable(&n)?
                || Self::disabled_from_data(&data, &n)
            {
                continue;
            }
            if Self::fallback_from_data(&data, &n) {
                fallbacks.push(n);
            } else {
                primaries.push(n);
            }
        }
        if primaries.is_empty() && fallbacks.is_empty() {
            return Ok((None, "none".into()));
        }
        let collected;
        let usage = match usage {
            Some(u) => u,
            None => {
                collected = self.usage_by_account()?;
                &collected
            }
        };

        if let Some(cur) = current_num
            && Self::fallback_from_data(&data, cur)
        {
            let mut best: Option<(f64, &String)> = None;
            for n in &primaries {
                if let Some(h) = account_headroom(usage.get(n).and_then(Option::as_ref), models)
                    && h > 0.0
                    && best.is_none_or(|(b, _)| h > b)
                {
                    best = Some((h, n));
                }
            }
            if let Some((_, n)) = best {
                return Ok((Some(n.clone()), String::new()));
            }
        }

        let (target, note) = rank(current_num, &primaries, models, usage);
        if target.is_some() || fallbacks.is_empty() {
            return Ok((target, note.into()));
        }
        let rerun = match note {
            "none" | "exhausted" => true,
            "stay" => current_num.is_some_and(|c| self.over_its_line(&data, c, models, usage)),
            _ => false,
        };
        if !rerun {
            return Ok((None, note.into()));
        }
        let (target, fallback_note) = rank(current_num, &fallbacks, models, usage);
        if target.is_some() || note == "none" {
            return Ok((target, fallback_note.into()));
        }
        Ok((None, note.into()))
    }

    /// Slots that provably authenticate as the same account.
    ///
    /// Impossible by construction, so a collision means one slot's credential
    /// was overwritten with another's (issue #117's end state) or the same
    /// account was registered twice. Two offline signals: an identical
    /// credential fingerprint across two slots, and the same non-empty
    /// `uuid` + org recorded for two slots (empty uuids, the add-token
    /// placeholders, never match). Two *generations* of one account carry
    /// different fingerprints and are not detectable here; the lockstep
    /// heuristic covers that.
    pub fn duplicate_account_warnings(
        &self,
        accounts_info: &[AccountInfoRow],
    ) -> Result<Vec<String>> {
        let data = self.get_sequence_data()?.unwrap_or_default();
        let mut by_fp: HashMap<String, String> = HashMap::new();
        let mut by_identity: HashMap<(String, String), String> = HashMap::new();
        let mut out = Vec::new();
        for row in accounts_info {
            let snum = row.number.to_string();
            let fp = if row.credentials.is_empty() {
                None
            } else {
                credential_fingerprint(&row.credentials)
            };
            if let Some(fp) = fp.filter(|f| !f.is_empty()) {
                match by_fp.get(&fp) {
                    Some(other) => out.push(format!(
                        "Account-{other} and Account-{snum} hold the same credential ({}) — one \
                         slot's backup was overwritten. Sign the missing account in again: cswap \
                         login N",
                        row.email
                    )),
                    None => {
                        by_fp.insert(fp, snum.clone());
                    }
                }
            }
            let uuid = accounts_of(&data)
                .and_then(|a| a.get(&snum))
                .and_then(Value::as_object)
                .map(|r| str_field(r, "uuid").trim().to_owned())
                .unwrap_or_default();
            if !uuid.is_empty() {
                let key = (uuid, row.org_uuid.clone());
                match by_identity.get(&key) {
                    Some(other) if *other != snum => out.push(format!(
                        "Account-{other} and Account-{snum} both authenticate as {} — remove or \
                         re-login one of them.",
                        row.email
                    )),
                    Some(_) => {}
                    None => {
                        by_identity.insert(key, snum);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Heuristic: slots whose usage moves in perfect lockstep.
    ///
    /// Two *generations* of one account (issue #117's poisoned end state)
    /// carry different fingerprints and untouched roster identities, but
    /// both tokens report the same account's usage: identical 5h *and* 7d
    /// percentages with reset instants within
    /// [`LOCKSTEP_RESET_TOLERANCE_S`]. Heuristic, not proof: it goes quiet
    /// once the older generation dies, and only rows where both windows carry
    /// a parseable `resets_at` are compared (two idle accounts at 0% are
    /// never flagged; API-key slots never reach the comparison). A session
    /// profile drifted to another account gives the same signature.
    pub fn lockstep_usage_warnings(
        &self,
        accounts_info: &[AccountInfoRow],
        entries: &BTreeMap<String, UsageEntry>,
    ) -> Vec<String> {
        struct Row {
            num: String,
            h5: Value,
            h5_ts: f64,
            d7: Value,
            d7_ts: f64,
        }
        let mut rows: Vec<Row> = Vec::new();
        for info in accounts_info {
            let num = info.number.to_string();
            let Some(Decision::Usage(usage)) =
                entries.get(&num).and_then(UsageEntry::decision_value)
            else {
                continue;
            };
            let (Some(Value::Object(h5)), Some(Value::Object(d7))) =
                (usage.get("five_hour"), usage.get("seven_day"))
            else {
                continue;
            };
            let pct = |w: &Map<String, Value>| w.get("pct").filter(|v| !v.is_null()).cloned();
            let ts =
                |w: &Map<String, Value>| parse_reset_ts(w.get("resets_at").and_then(Value::as_str));
            let (Some(h5_pct), Some(d7_pct), Some(h5_ts), Some(d7_ts)) =
                (pct(h5), pct(d7), ts(h5), ts(d7))
            else {
                continue;
            };
            rows.push(Row {
                num,
                h5: h5_pct,
                h5_ts,
                d7: d7_pct,
                d7_ts,
            });
        }
        // A tolerance is not an equality, so the comparison is pairwise over
        // the managed slots (single digits). The break keeps a slot to one
        // warning when several earlier slots match it.
        let same = |a: &Value, b: &Value| match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => x == y,
            _ => a == b,
        };
        let mut out = Vec::new();
        for (i, r) in rows.iter().enumerate() {
            for o in &rows[..i] {
                if same(&r.h5, &o.h5)
                    && same(&r.d7, &o.d7)
                    && (r.h5_ts - o.h5_ts).abs() <= LOCKSTEP_RESET_TOLERANCE_S
                    && (r.d7_ts - o.d7_ts).abs() <= LOCKSTEP_RESET_TOLERANCE_S
                {
                    out.push(format!(
                        "Account-{} and Account-{} report identical usage and matching reset \
                         times — they may be the same account (issue #117). If it persists, sign \
                         the missing account in again: cswap login N",
                        o.num, r.num
                    ));
                    break;
                }
            }
        }
        out
    }

    /// The `list --json` payload from one pass's accounts and usage.
    ///
    /// Each row carries the decision-grade value (last-good only while
    /// recent enough to act on), so scripts keying on `usageStatus == "ok"`
    /// never act on old data. The warnings are additive fields, absent when
    /// clean, never printed: stdout stays one JSON object.
    pub fn build_list_payload(
        &self,
        accounts_info: &[AccountInfoRow],
        entries: &BTreeMap<String, UsageEntry>,
        plans: Option<&BTreeMap<String, Value>>,
    ) -> Result<Map<String, Value>> {
        let seq = self.get_sequence_data()?.unwrap_or_default();
        let now = self.now();
        let clock = self.env.clock.now();
        let empty = UsageEntry::default();
        let mut active_num: Option<i64> = None;
        let mut accounts = Vec::new();
        for row in accounts_info {
            let num = row.number.to_string();
            if row.is_active {
                active_num = Some(row.number);
            }
            let entry = entries.get(&num).unwrap_or(&empty);
            let login_expires_at = oauth::login_expires_at_iso(&row.credentials);
            let account = AccountRow {
                number: row.number,
                email: &row.email,
                org_name: &row.org_name,
                org_uuid: &row.org_uuid,
                active: row.is_active,
                usage_entry: None,
                usage_fetched_at: None,
                usage_age_s: None,
                last_good_usage: None,
                last_error: None,
                backoff_until: None,
                alias: &row.alias,
                disabled: Self::disabled_from_data(&seq, &num),
                fallback: Self::fallback_from_data(&seq, &num),
                policy: Self::policy_from_data(&seq, &num),
                login_expires_at: login_expires_at.as_deref(),
                subscription_plan: plans.and_then(|p| p.get(&num)),
            }
            .with_entry(entry, now);
            accounts.push(Value::Object(account_row(&account, clock)));
        }
        let mut payload = Map::new();
        payload.insert("schemaVersion".into(), Value::from(SCHEMA_VERSION));
        payload.insert(
            "activeAccountNumber".into(),
            active_num.map_or(Value::Null, Value::from),
        );
        payload.insert("accounts".into(), Value::Array(accounts));
        let dup = self.duplicate_account_warnings(accounts_info)?;
        if !dup.is_empty() {
            payload.insert("duplicateAccountWarnings".into(), dup.into());
        }
        let lockstep = self.lockstep_usage_warnings(accounts_info, entries);
        if !lockstep.is_empty() {
            payload.insert("lockstepUsageWarnings".into(), lockstep.into());
        }
        let unclaimed = self.list_unclaimed_credentials();
        if !unclaimed.is_empty() {
            let mut ids: Vec<String> = unclaimed.keys().cloned().collect();
            ids.sort();
            payload.insert("unclaimedCredentials".into(), ids.into());
        }
        Ok(payload)
    }
}
