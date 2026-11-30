//! The supported read path for dashboards and GUI shells. Ports
//! `snapshot_source.py`.
//!
//! Pacing is store-governed: the usage store's persisted poll plans plus its
//! freshness, backoff and claim gates (decided atomically in
//! [`UsageStore::reserve`](crate::usage_store::UsageStore::reserve)) cap every
//! surface at the same per-account cadence, so a dashboard repainting every
//! few seconds and a one-shot `cswap list` produce identical network
//! behaviour. [`SnapshotSource`] therefore runs the same on-demand pass as
//! `cswap list` (`fetch = None`) on each take, and the store decides which
//! accounts, if any, may actually be fetched. `store_only` is for shells that
//! host an auto engine, which already collects on its own schedule.
//!
//! [`SnapshotSource::take`] blocks (file locks, Keychain subprocesses,
//! network): call it from a background thread, never a UI event loop.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use crate::Result;
use crate::json_output::USAGE_TOKEN_EXPIRED;
use crate::models::{AccountSnapshot, AccountsSnapshot};
use crate::switcher::Switcher;
use crate::usage_store::UsageEntry;

/// What a [`SnapshotSource`] reads: the switcher, or a stand-in in tests.
pub trait SnapshotProvider {
    /// [`Switcher::accounts_snapshot`].
    fn accounts_snapshot(&self, fetch: Option<&BTreeSet<String>>) -> Result<AccountsSnapshot>;
    /// [`Switcher::refresh_subscription_plans`].
    fn refresh_subscription_plans(&self) -> Result<()>;
}

impl SnapshotProvider for Switcher {
    fn accounts_snapshot(&self, fetch: Option<&BTreeSet<String>>) -> Result<AccountsSnapshot> {
        Switcher::accounts_snapshot(self, fetch)
    }
    fn refresh_subscription_plans(&self) -> Result<()> {
        Switcher::refresh_subscription_plans(self)
    }
}

impl<T: SnapshotProvider + ?Sized> SnapshotProvider for Arc<T> {
    fn accounts_snapshot(&self, fetch: Option<&BTreeSet<String>>) -> Result<AccountsSnapshot> {
        (**self).accounts_snapshot(fetch)
    }
    fn refresh_subscription_plans(&self) -> Result<()> {
        (**self).refresh_subscription_plans()
    }
}

/// Takes one coherent snapshot per call; the store paces the network.
///
/// `full` (the user's explicit refresh) is accepted for API stability but is
/// no faster than a normal pass: even an explicit refresh is capped by the
/// store's serve TTL and poll plans. `store_only` reads the store without any
/// network eligibility.
pub struct SnapshotSource<P: SnapshotProvider = Arc<Switcher>> {
    pub provider: P,
    last: Mutex<Option<AccountsSnapshot>>,
    plans_lock: Mutex<()>,
}

impl<P: SnapshotProvider> SnapshotSource<P> {
    pub fn new(provider: P) -> Self {
        SnapshotSource {
            provider,
            last: Mutex::new(None),
            plans_lock: Mutex::new(()),
        }
    }

    /// Blocking snapshot pass; call from a worker thread.
    pub fn take(&self, full: bool, store_only: bool) -> Result<AccountsSnapshot> {
        let _ = full;
        let none = BTreeSet::new();
        let fetch = store_only.then_some(&none);
        let snap = self.provider.accounts_snapshot(fetch)?;
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        let snap = reconcile(last.as_ref(), snap);
        *last = Some(snap.clone());
        Ok(snap)
    }

    /// Refresh due subscription plans; blocking, so call it from a worker.
    ///
    /// The counterpart of `take(store_only = true)`, which never reaches the
    /// network: a shell whose snapshots are store-only calls this to keep its
    /// plan labels current. Overlapping calls collapse into the running one.
    /// Display-only, so a failure is logged and goes no further.
    pub fn refresh_plans(&self) {
        let Ok(_guard) = self.plans_lock.try_lock() else {
            return;
        };
        if let Err(e) = self.provider.refresh_subscription_plans() {
            log::debug!("plan refresh failed: {e}");
        }
    }
}

fn reconcile(last: Option<&AccountsSnapshot>, mut snap: AccountsSnapshot) -> AccountsSnapshot {
    let Some(last) = last else {
        return snap;
    };
    let previous: HashMap<&str, &AccountSnapshot> = last
        .accounts
        .iter()
        .map(|acc| (acc.number.as_str(), acc))
        .collect();
    let taken_at = snap.taken_at;
    for acc in &mut snap.accounts {
        let prev = previous.get(acc.number.as_str()).copied();
        reconcile_account(acc, prev, taken_at);
    }
    snap
}

fn reconcile_account(acc: &mut AccountSnapshot, prev: Option<&AccountSnapshot>, taken_at: f64) {
    let Some(prev) = prev else { return };
    if account_identity(acc) != account_identity(prev) {
        return;
    }
    let prev_fetched = prev.usage.fetched_at;
    let fetched = acc.usage.fetched_at;
    // A late worker's older reading never replaces a newer one.
    if let Some(pf) = prev_fetched
        && fetched.is_none_or(|f| f < pf)
    {
        acc.usage = with_current_age(&prev.usage, taken_at);
        return;
    }
    if acc.usage.sentinel.is_some() {
        return;
    }
    // An expired-token sentinel stays until a newer reading lands.
    if prev.usage.sentinel.as_deref() == Some(USAGE_TOKEN_EXPIRED) && fetched == prev_fetched {
        acc.usage.sentinel = Some(USAGE_TOKEN_EXPIRED.into());
    }
}

/// The identity discriminator for a slot across snapshots.
///
/// The single definition of "same account": snapshot reconciliation here and
/// a view's snapshot merge must agree, or an identity change (a slot re-used
/// by another login) is detected by one and missed by the other.
pub fn account_identity(acc: &AccountSnapshot) -> (&str, &str, &str) {
    (&acc.email, &acc.org_uuid, &acc.kind)
}

fn with_current_age(usage: &UsageEntry, taken_at: f64) -> UsageEntry {
    let mut usage = usage.clone();
    if let Some(fetched) = usage.fetched_at {
        usage.age_s = Some((taken_at - fetched).max(0.0));
    }
    usage
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_output::USAGE_API_KEY;
    use serde_json::json;
    use std::cell::RefCell;

    /// Python's `FakeSwitcher` from `tests/test_tui.py`.
    struct Fake {
        accounts: RefCell<Vec<AccountSnapshot>>,
        fetch_sets: RefCell<Vec<Option<BTreeSet<String>>>>,
        refresh: Box<dyn Fn() -> Result<()>>,
    }

    impl SnapshotProvider for &Fake {
        fn accounts_snapshot(&self, fetch: Option<&BTreeSet<String>>) -> Result<AccountsSnapshot> {
            self.fetch_sets.borrow_mut().push(fetch.cloned());
            let accounts = self.accounts.borrow().clone();
            Ok(AccountsSnapshot {
                active_number: accounts
                    .iter()
                    .find(|a| a.is_active)
                    .map(|a| a.number.clone()),
                accounts,
                taken_at: 1000.0,
            })
        }
        fn refresh_subscription_plans(&self) -> Result<()> {
            (self.refresh)()
        }
    }

    fn fake(accounts: Vec<AccountSnapshot>) -> Fake {
        Fake {
            accounts: RefCell::new(accounts),
            fetch_sets: RefCell::new(Vec::new()),
            refresh: Box::new(|| Ok(())),
        }
    }

    fn account(num: u32, email: &str, kind: &str, usage: UsageEntry) -> AccountSnapshot {
        AccountSnapshot {
            number: num.to_string(),
            email: email.into(),
            is_active: num == 1,
            kind: kind.into(),
            switchable: true,
            usage,
            ..Default::default()
        }
    }

    /// `make_usage_at(fetched_at, pct=50.0, sentinel=None)`.
    fn usage_at(fetched_at: Option<f64>, pct: f64, sentinel: Option<&str>) -> UsageEntry {
        UsageEntry {
            sentinel: sentinel.map(Into::into),
            last_good: Some(json!({"five_hour": {"pct": pct}})),
            fetched_at,
            age_s: fetched_at.map(|_| 0.0),
            ..Default::default()
        }
    }

    fn one(num: u32, usage: UsageEntry) -> Vec<AccountSnapshot> {
        vec![account(num, "a@example.com", "oauth", usage)]
    }

    #[test]
    fn every_pass_is_store_governed() {
        let f = fake(vec![
            account(1, "a@example.com", "oauth", UsageEntry::default()),
            account(2, "b@example.com", "oauth", UsageEntry::default()),
        ]);
        let source = SnapshotSource::new(&f);
        source.take(false, false).unwrap();
        source.take(false, false).unwrap();
        source.take(true, false).unwrap();
        assert_eq!(*f.fetch_sets.borrow(), vec![None, None, None]);
    }

    #[test]
    fn store_only_never_fetches() {
        let f = fake(one(1, UsageEntry::default()));
        let source = SnapshotSource::new(&f);
        source.take(false, true).unwrap();
        assert_eq!(*f.fetch_sets.borrow(), vec![Some(BTreeSet::new())]);
    }

    #[test]
    fn expired_sentinel_retained_until_fetched_at_advances() {
        let f = fake(one(
            1,
            usage_at(Some(100.0), 50.0, Some(USAGE_TOKEN_EXPIRED)),
        ));
        let source = SnapshotSource::new(&f);
        let sentinel = |s: &SnapshotSource<&Fake>, store_only| {
            s.take(false, store_only).unwrap().accounts[0]
                .usage
                .sentinel
                .clone()
        };
        assert_eq!(
            sentinel(&source, false).as_deref(),
            Some(USAGE_TOKEN_EXPIRED)
        );
        *f.accounts.borrow_mut() = one(1, usage_at(Some(100.0), 50.0, None));
        assert_eq!(
            sentinel(&source, true).as_deref(),
            Some(USAGE_TOKEN_EXPIRED)
        );
        *f.accounts.borrow_mut() = one(1, usage_at(Some(101.0), 50.0, None));
        assert_eq!(sentinel(&source, true), None);
    }

    #[test]
    fn expired_sentinel_clears_on_superseding_sentinel() {
        let f = fake(one(
            1,
            usage_at(Some(100.0), 50.0, Some(USAGE_TOKEN_EXPIRED)),
        ));
        let source = SnapshotSource::new(&f);
        source.take(false, false).unwrap();
        *f.accounts.borrow_mut() = vec![account(
            1,
            "a@example.com",
            "api_key",
            usage_at(None, 50.0, Some(USAGE_API_KEY)),
        )];
        let snap = source.take(false, true).unwrap();
        assert_eq!(
            snap.accounts[0].usage.sentinel.as_deref(),
            Some(USAGE_API_KEY)
        );
    }

    #[test]
    fn expired_sentinel_clears_on_identity_replacement() {
        let f = fake(vec![account(
            1,
            "old@example.com",
            "oauth",
            usage_at(Some(100.0), 50.0, Some(USAGE_TOKEN_EXPIRED)),
        )]);
        let source = SnapshotSource::new(&f);
        source.take(false, false).unwrap();
        *f.accounts.borrow_mut() = vec![account(
            1,
            "new@example.com",
            "oauth",
            usage_at(Some(100.0), 50.0, None),
        )];
        assert_eq!(
            source.take(false, true).unwrap().accounts[0].usage.sentinel,
            None
        );
    }

    #[test]
    fn late_worker_fetched_at_regression_is_rejected() {
        let f = fake(one(1, usage_at(Some(200.0), 80.0, None)));
        let source = SnapshotSource::new(&f);
        source.take(false, false).unwrap();
        *f.accounts.borrow_mut() = one(1, usage_at(Some(100.0), 10.0, None));
        let usage = source.take(false, true).unwrap().accounts[0].usage.clone();
        assert_eq!(usage.fetched_at, Some(200.0));
        assert_eq!(usage.last_good.unwrap()["five_hour"]["pct"], json!(80.0));
        // Its age is restated against the new snapshot's clock.
        assert_eq!(usage.age_s, Some(800.0));
    }

    #[test]
    fn late_expired_sentinel_cannot_replace_newer_usage() {
        let f = fake(one(1, usage_at(Some(200.0), 80.0, None)));
        let source = SnapshotSource::new(&f);
        source.take(false, false).unwrap();
        *f.accounts.borrow_mut() = one(1, usage_at(Some(100.0), 10.0, Some(USAGE_TOKEN_EXPIRED)));
        let usage = source.take(false, true).unwrap().accounts[0].usage.clone();
        assert_eq!(usage.sentinel, None);
        assert_eq!(usage.fetched_at, Some(200.0));
        assert_eq!(usage.last_good.unwrap()["five_hour"]["pct"], json!(80.0));
    }

    #[test]
    fn overlapping_refreshes_collapse() {
        let calls = std::rc::Rc::new(RefCell::new(0));
        let c = calls.clone();
        let mut f = fake(Vec::new());
        f.refresh = Box::new(move || {
            *c.borrow_mut() += 1;
            Ok(())
        });
        let source = SnapshotSource::new(&f);
        // A refresh already running holds the lock: this one collapses into it.
        let running = source.plans_lock.lock().unwrap();
        source.refresh_plans();
        assert_eq!(*calls.borrow(), 0);
        drop(running);
        source.refresh_plans();
        assert_eq!(*calls.borrow(), 1);
    }

    #[test]
    fn a_failure_goes_no_further_and_releases() {
        let calls = std::rc::Rc::new(RefCell::new(0));
        let c = calls.clone();
        let mut f = fake(Vec::new());
        f.refresh = Box::new(move || {
            *c.borrow_mut() += 1;
            Err(crate::Error::Keychain("keychain".into()))
        });
        let source = SnapshotSource::new(&f);
        source.refresh_plans();
        source.refresh_plans();
        assert_eq!(*calls.borrow(), 2);
    }
}
