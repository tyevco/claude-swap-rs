//! Adaptive usage scheduling: the engine's per-tick collection.
//!
//! The baseline request volume is O(1) per tick (the active account plus ONE
//! due candidate, stalest data first) instead of every account in parallel.
//! The per-account cadence itself (movement, threshold distance, urgent
//! mode, 429 recovery) lives in `poll_policy`, is persisted in the usage
//! store by whichever collector fetched, and is shared by every surface. The
//! engine escalates to a full candidate refresh only when a switch could be
//! near: one of the active account's windows within `ESCALATION_MARGIN_PCT`
//! of its own line, or active usage unknown. The consume-first trigger can
//! fire outside that band; there it decides provisionally on the stored
//! snapshot and escalates at commit time (the two-phase commit in the tick).

use std::collections::{BTreeMap, BTreeSet};

use super::{AutoSwitchEngine, Headroom, Reading, Runtime, Usage, active_reading_blind};
use crate::Result;
use crate::json_output::USAGE_TOKEN_EXPIRED;
use crate::lines::window_line;
use crate::oauth;
use crate::poll_policy::{
    ACTIVE_MAX_INTERVAL_S, ESCALATION_MARGIN_PCT, EXHAUSTED_INTERVAL_S, MIN_INTERVAL_S, binding_pct,
};
use crate::usage_store::{UsageEntry, due_candidate, plan_oversleeps_interval};

/// Decision values per account.
pub(crate) fn usage_of(entries: &BTreeMap<String, UsageEntry>) -> Usage {
    entries
        .iter()
        .map(|(n, e)| (n.clone(), Reading::of(e)))
        .collect()
}

/// Per-account headroom derived from decision values.
pub(crate) fn headroom_by_account(usage: &Usage, models: &[String]) -> Headroom {
    usage
        .iter()
        .map(|(n, v)| (n.clone(), oauth::account_headroom(v.dict(), models)))
        .collect()
}

/// What one tick collected.
pub(crate) struct Collected {
    pub entries: BTreeMap<String, UsageEntry>,
    pub usage: Usage,
    pub headroom: Headroom,
}

impl AutoSwitchEngine {
    /// Two-phase usage collection with an O(1) baseline.
    ///
    /// Phase A fetches the active account (when its persisted poll plan says
    /// it is due) plus ONE due candidate (the stalest: never-fetched first,
    /// then oldest); everyone else is served from the store. When no primary
    /// candidate is due, the alternate slot goes to a disabled account or an
    /// idle fallback account, so those are read at the slow rate. Phase B
    /// refetches ALL primary candidates when a switch could be near: one of
    /// the active's windows within `ESCALATION_MARGIN_PCT` of its own line,
    /// or active usage unknown (failover must not run on stale candidate
    /// data). Not while the active is blind below its lines
    /// (`active_reading_blind`): its reading cannot move, and the tick reads
    /// the landings itself once it may leave. Fallback accounts are not
    /// escalated: the tick that would admit them fetches them.
    ///
    /// Stalest-first needs no rotation cursor: it reads the persisted store,
    /// so the loop and cron-driven `--once` runs schedule identically.
    /// Backoff is enforced by the collector even for the active account, and
    /// during an idle-hold no candidate is polled at all.
    pub(crate) fn collect_scheduled_usage(
        &self,
        rt: &Runtime,
        current: &str,
        quarantined: &BTreeSet<String>,
        threshold: Option<f64>,
        weekly_threshold: Option<f64>,
    ) -> Result<Collected> {
        let now = self.now();
        // Quarantined accounts can never be switch targets, so spending the
        // single alternate poll slot (or an escalation fetch) on one is
        // wasted. Fallback accounts are not candidates here (see above).
        let candidates: Vec<String> = self
            .switcher
            .primary_switchable_account_numbers()?
            .into_iter()
            .filter(|n| n != current && !quarantined.contains(n))
            .collect();

        let pre = self.entries(Some(&BTreeSet::new()), false)?;
        let mut plan = BTreeSet::new();
        let active_pre = pre.get(current);
        // The active account is nominated when never fetched, poll-due per
        // its persisted plan, or (no plan yet) past the normal cadence floor.
        // A candidate-style plan left over from a role change the switcher
        // never saw (a manual login) is overridden past the active age cap.
        let stale_candidate_plan = active_pre.is_some_and(|a| {
            a.age_s.is_some_and(|age| age >= ACTIVE_MAX_INTERVAL_S)
                && a.poll_interval_s.unwrap_or(0.0) > ACTIVE_MAX_INTERVAL_S
                && binding_pct(a.last_good.as_ref(), &self.models).unwrap_or(0.0) < 100.0
        });
        let overslept_plan = active_pre.is_some_and(|a| plan_oversleeps_interval(a, now));
        let due = match active_pre {
            None => true,
            Some(a) => match a.age_s {
                None => true,
                Some(age) => {
                    stale_candidate_plan
                        || overslept_plan
                        || a.next_poll_at.is_some_and(|next| now >= next)
                        || (a.next_poll_at.is_none() && age >= MIN_INTERVAL_S)
                }
            },
        };
        if due {
            plan.insert(current.to_owned());
        }
        if rt.idle_hold_since.is_none() {
            let mut pick = due_candidate(&candidates, &pre, now);
            if pick.is_none() {
                // Disabled accounts and idle fallback accounts: read only
                // when no primary candidate is due.
                let mut slow: Vec<String> = self
                    .switcher
                    .disabled_account_numbers()?
                    .into_iter()
                    .filter(|n| n != current && !quarantined.contains(n))
                    .collect();
                for n in self.fallback_pool(current, quarantined)? {
                    if !slow.contains(&n) {
                        slow.push(n);
                    }
                }
                pick = due_candidate(&slow, &pre, now);
            }
            if let Some(pick) = pick {
                plan.insert(pick);
            }
        }
        // A candidate-style plan on the active slot is deliberately
        // overridden after the active age cap; every other baseline
        // nomination preserves a valid future plan under the store lock.
        let mut entries = self.entries(Some(&plan), !stale_candidate_plan)?;
        let mut usage = usage_of(&entries);

        let active_value = usage.get(current).and_then(Reading::dict);
        let active_headroom = oauth::account_headroom(active_value, &self.models);
        // No threshold means "the engine's own" for BOTH lines: `None` is a
        // legal weekly value, so it cannot mean "not passed".
        let (threshold, weekly_threshold) = match threshold {
            Some(t) => (t, weekly_threshold),
            None => {
                let s = self.settings();
                (s.threshold, s.weekly_threshold)
            }
        };
        // Any window of the active within the margin of ITS OWN line: a 5h
        // window closing on its line under a flat, higher weekly window is a
        // switch that is near, whatever the binding max says.
        let active_windows = oauth::relevant_windows(active_value, &self.models);
        let near_a_line = active_windows.iter().any(|w| {
            w.pct >= window_line(&w.label, threshold, weekly_threshold) - ESCALATION_MARGIN_PCT
        });
        // A blind active below its lines is waiting out its count, on a
        // reading that cannot move; refreshing every peer on each waiting
        // tick would only spend their request budgets.
        let waiting_blind = active_reading_blind(entries.get(current), now)
            && !active_windows
                .iter()
                .any(|w| w.pct >= window_line(&w.label, threshold, weekly_threshold));
        let active_expired =
            matches!(usage.get(current), Some(Reading::Sentinel(s)) if s == USAGE_TOKEN_EXPIRED);
        let escalate = !candidates.is_empty()
            && !waiting_blind
            && ((active_headroom.is_none() && !active_expired)
                || (active_headroom.is_some() && near_a_line));
        if escalate {
            let mut escalation: BTreeSet<String> = candidates.iter().cloned().collect();
            escalation.insert(current.to_owned());
            // Escalation may beat ordinary candidate plans, but a
            // decision-trusted exhausted row cannot be a target: keep any
            // wider post-429 plan instead of refetching that token at the
            // all-exhausted wake cadence.
            escalation.retain(|num| {
                let Some(entry) = entries.get(num) else {
                    return true;
                };
                let planned =
                    oauth::account_headroom(usage.get(num).and_then(Reading::dict), &self.models);
                !(entry.next_poll_at.is_some_and(|next| now < next)
                    && entry.poll_interval_s.unwrap_or(0.0) > EXHAUSTED_INTERVAL_S
                    && planned.is_some_and(|h| h <= 0.0))
            });
            entries = self.entries(Some(&escalation), false)?;
            usage = usage_of(&entries);
        }
        let headroom = headroom_by_account(&usage, &self.models);
        Ok(Collected {
            entries,
            usage,
            headroom,
        })
    }
}
