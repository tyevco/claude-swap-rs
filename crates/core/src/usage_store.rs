//! Per-account usage table: last-known-good measurements and fetch/backoff
//! state. Ports `usage_store.py`.
//!
//! `cache/usage.json`, `schemaVersion: 2`. A file without that version (the
//! older all-or-nothing snapshot) reads as empty: its data had a 15 s shelf
//! life anyway. A failed fetch updates the error/backoff fields and never
//! touches the last-good measurement (stale-on-error), so one failure does not
//! blank an account. `--list`/`--status` (on-demand refresh of stale entries)
//! and `cswap auto` (scheduled polling) share the table, so each learns from
//! the other's fetches.
//!
//! The store persists only *measurements* (`lastGood`) and *fetch state*
//! (failures, backoff, poll schedule). Sentinel states ("api key", "token
//! expired", ...) are derived fresh by the collector on every pass and
//! overlaid on the read model ([`UsageEntry::sentinel`]); they are never
//! written, so a stale sentinel cannot outlive the condition behind it.
//!
//! Locking protocol, which never holds the lock across network I/O:
//! (a) lock, read, decide and claim the fetch set (stamp `claimUntil`), unlock;
//! (b) fetch with no lock held;
//! (c) lock, re-read, merge outcomes, clear the claim, write, unlock.
//! The bounded lease lets concurrent collectors skip accounts another process
//! is still fetching; recording the outcome releases it and a crashed
//! claimer's lease ages out. The collector records per *batch*, so a fast
//! account's lease is held until its batch's slowest fetch lands: the lease
//! TTL is sized for the whole batch, not one request.
//!
//! Rows are kept as JSON maps, not a typed struct, so a read-modify-write
//! carries fields this version does not know through unchanged.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, Value};

use crate::locking::{DEFAULT_TIMEOUT, FileLock};
use crate::oauth::{self, number_like};
use crate::poll_policy::{
    EDGE_BACKOFF_S, EXHAUSTED_INTERVAL_S, JITTER_FRAC, RESET_SLACK_S, parse_reset_ts,
};
pub use crate::poll_policy::{RECENT_429_WINDOW_S, SERVE_TTL_S};
use crate::settings::atomic_write_json;
use crate::{Env, Result};

pub const SCHEMA_VERSION: i64 = 2;
pub const USAGE_FILE: &str = "usage.json";
pub const USAGE_LOCK_FILE: &str = ".usage.lock";

/// Trusted for switch decisions; older reads as headroom unknown.
///
/// Freshness is the reader's judgment per purpose, not a global TTL.
/// [`SERVE_TTL_S`] (fresher than this: serve without fetching) doubles as the
/// per-account sustained-rate governor; see `poll_policy` for the measured
/// budget it must stay under.
pub const STALE_OK_S: f64 = 300.0;

/// In-flight claim window: just-claimed accounts are skipped.
///
/// Covers the bounded refresh + usage path, the full inventory's stagger and
/// executor queueing, so another surface cannot reclaim a request that is
/// still in flight. A crashed collector waiting 90 s stays below the
/// provider-safe polling interval.
pub const CLAIM_TTL_S: f64 = 90.0;
/// Claim window for rows written by an older collector that stamps only
/// `lastAttemptAt`.
pub const LEGACY_CLAIM_TTL_S: f64 = 10.0;

/// Ceiling on deliberate staleness.
///
/// Failure backoff and a scheduler-chosen cadence extend decision trust past
/// [`STALE_OK_S`], but never past this: a forever-failing account must
/// eventually read as unknown so the unknown-path machinery (escalate-all,
/// unhealthy ticks, verified failover) takes back over. It overrides even a
/// Retry-After longer than itself: trust must never be server-controlled and
/// unbounded.
pub const TRUST_MAX_AGE_S: f64 = 3600.0;

/// Ceiling on 429-stale data.
///
/// A usage-endpoint 429 throttles *usage requests*; it does not move the
/// account's real 5h/7d windows. Usage only rises within a window, so
/// `lastGood` is a valid lower bound on the true usage right up to the
/// window's reset, and is trusted until then (data-driven, not a fixed
/// clock), as Claude Code 2.1.208 shows last-known usage when rate-limited.
/// Flipping it to unknown early made a throttled account an unusable switch
/// target and drove failover flapping while the account was fine. This
/// ceiling bounds that trust for data that carries no `resets_at` and for a
/// far-future or malformed one. Non-429 failures always use
/// [`TRUST_MAX_AGE_S`]: a timeout is no evidence `lastGood` still holds.
pub const RATE_LIMIT_TRUST_MAX_AGE_S: f64 = 7200.0;

/// Failure backoff without a Retry-After: `30 s · 2^(n-1)`, capped.
pub const BACKOFF_BASE_S: f64 = 30.0;
pub const BACKOFF_CAP_S: f64 = 600.0;
/// Exponent clamp for a permanently failing account whose failure count
/// grows forever. The curve saturates at [`BACKOFF_CAP_S`] by shift 5, so any
/// clamp above that is behaviour-preserving.
pub const BACKOFF_MAX_SHIFT: i64 = 32;

/// Added to an hour-scale Retry-After so the retry lands past the server's
/// deadline rather than on it.
///
/// The usage endpoint enforces a request budget on non-first-party
/// User-Agents (proven 2026-07-11: an idle token polling alone trips it;
/// `poll_policy` documents the measured shape). Cumulative polling from
/// cswap's own surfaces is what saturates it. Retry-After tells the rules
/// apart:
///
/// - `Retry-After: 0` is the saturated-budget edge: the trailing hour's budget
///   is spent and frees only as old requests age out, so immediate retries
///   mostly prolong it. Wait at least `poll_policy::EDGE_BACKOFF_S`.
/// - `Retry-After: N > 0` is the burst rule (several rapid requests on one
///   token: a hard block; measured accurate, counting down to a fixed
///   wall-clock deadline, not re-armed by probing). A block spans up to the
///   endpoint's ~1 h rolling window, and honouring the whole Retry-After
///   spends one request per block instead of re-probing inside it.
///
/// Honouring it *exactly* is not enough: the server is not reliably ready at
/// the deadline. Measured over one machine's log on 2026-08-03 (the figures
/// age as the log grows; re-derive them with the method below), 20 of 35
/// positive lapse gaps re-blocked within 900 s of their own deadline
/// (+2 s..+887 s), each earning a fresh full hour; the next one is +1004 s, so
/// the distribution is bimodal and 900 s clears the band by 13 s. The margin
/// is absolute, not a fraction of the ask: Retry-After counts down to a fixed
/// deadline, so a machine polling into a block another one opened sees only
/// the remainder, and a fraction of that shrinks toward zero exactly when it
/// matters.
///
/// Method: parse `claude-swap.log` lines "Usage fetch failed for account N:
/// http-429, retry-after Ks"; exclude K == 0 (the saturated-budget edge, a
/// different rule); group the rest per account into blocks by clustering on
/// the deadline `ts + K` (a new block opens when the deadline jumps forward
/// past a tolerance; stable for 5 s..300 s). 41 blocks result, 40 opened at
/// exactly K = 3600; 34 of 75 observations land mid-block. The lapse gap is a
/// block's next observation's time minus the prior block's opening
/// deadline. 3 of 38 raw gaps are negative (the next block opened before the
/// prior deadline) and are excluded. Reading the block's *last* deadline
/// instead gives 21 of 36 and moves the band edge nowhere: +887 s either way.
pub const RETRY_AFTER_MARGIN_S: f64 = 900.0;

/// Bound on a 429's Retry-After plus [`RETRY_AFTER_MARGIN_S`], so a
/// pathological header cannot park an account for hours.
///
/// 40 of 41 observed blocks opened at exactly 3600 (method at
/// [`RETRY_AFTER_MARGIN_S`]), and 3600 + 900 = this. Above 3600 the cap eats
/// the margin, deliberately: an ask past the measured window is outside the
/// evidence, and bounding it matters more there. If real blocks ever open
/// above 3600, raise this with the shape.
pub const RETRY_AFTER_FLOOR_CAP_S: f64 = 4500.0;

/// Strikes at which a dead refresh-token lineage is quarantined.
///
/// The token endpoint answering `invalid_grant` ("Refresh token not found or
/// invalid") is definitive: only a re-login helps, and each retry with a dead
/// token draws a fresh 401/429. A quarantined account is not fetched and the
/// collector surfaces "re-login needed". A success, or a credential refresh
/// through login/add, resets the count. `reserve`'s `struck_ok` is how a
/// replacement login gets its attempt.
pub const AUTH_DEAD_STRIKES: i64 = 1;

/// Fetch errors that prove the stored credential permanently unusable. Only
/// these advance the dead-token strike count; a transient 429/timeout is no
/// evidence either way. A credential with no refresh token cannot be healed
/// by any retry either.
pub const PERMANENT_AUTH_ERRORS: &[&str] = &["invalid_grant", "no_refresh_token"];

/// `(email, organizationUuid)`: the identity a slot number currently maps to.
pub type SlotIdentity = (String, String);
/// Slot number → identity, as callers pass it to every store method.
pub type Identities = BTreeMap<String, SlotIdentity>;
/// `(nextPollAt, pollIntervalS)` for one slot.
pub type PollPlan = (Option<f64>, Option<f64>);

/// Outcome of one fetch attempt, as handed to [`UsageStore::record`].
///
/// Exactly one of three shapes:
/// - success: `error` and `sentinel` are `None` (`usage` may still be `None`
///   when the response carried no window data);
/// - failure: `error` set (with an optional `retry_after_s`);
/// - sentinel: `sentinel` set, a derived state ("token expired" with an owner
///   present, ...), recorded as a no-op: sentinels are re-derived every pass.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FetchRecord {
    pub usage: Option<Value>,
    pub error: Option<String>,
    pub retry_after_s: Option<f64>,
    pub sentinel: Option<String>,
    /// Fingerprint of the credential whose refresh token was POSTed when a
    /// permanent auth error came back. Strikes bind to it:
    /// [`UsageEntry::token_dead`] holds only while the stored credential
    /// still fingerprints to the struck generation, so any credential-writing
    /// path heals the strike. `None` on non-auth outcomes and from writers
    /// without the field; those strikes bind unconditionally.
    pub struck_fp: Option<String>,
    /// Hash of the access token a live session's read-only fetch was refused
    /// with. Rides on the sentinel and is the one thing a sentinel record
    /// persists: later passes skip the request while the credential still
    /// carries that token, and a success clears it.
    pub rejected_fp: Option<String>,
}

impl FetchRecord {
    pub fn success(usage: Option<Value>) -> Self {
        FetchRecord {
            usage,
            ..Default::default()
        }
    }

    pub fn failure(error: &str, retry_after_s: Option<f64>) -> Self {
        FetchRecord {
            error: Some(error.into()),
            retry_after_s,
            ..Default::default()
        }
    }

    pub fn sentinel(sentinel: &str) -> Self {
        FetchRecord {
            sentinel: Some(sentinel.into()),
            ..Default::default()
        }
    }
}

/// What a switch decision runs on: a sentinel, or a trusted reading.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Decision<'a> {
    Sentinel(&'a str),
    Usage(&'a Value),
}

/// Read model of one account's usage state at collect time.
///
/// `sentinel` is the collector's live overlay (never persisted); every other
/// field mirrors the stored row, except `age_s` (the age of `last_good`) and
/// `trust_extended`, both computed when the snapshot is taken.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageEntry {
    pub sentinel: Option<String>,
    pub last_good: Option<Value>,
    pub fetched_at: Option<f64>,
    pub age_s: Option<f64>,
    pub last_attempt_at: Option<f64>,
    pub consecutive_failures: i64,
    pub last_error: Option<String>,
    pub backoff_until: Option<f64>,
    pub next_poll_at: Option<f64>,
    pub poll_interval_s: Option<f64>,
    /// When this token last answered 429 (any Retry-After). Not cleared by a
    /// later success: the planner keeps the cadence floored at
    /// `poll_policy::POST_429_MIN_INTERVAL_S` until [`RECENT_429_WINDOW_S`]
    /// has passed, giving the saturated rolling-hour window time to age out.
    pub last_429_at: Option<f64>,
    /// Consecutive permanent-auth failures. At or above [`AUTH_DEAD_STRIKES`]
    /// the token is treated as dead: see [`UsageEntry::token_dead`].
    pub auth_dead_strikes: i64,
    /// Fingerprint of the generation the strikes condemned (absent on legacy
    /// rows: strikes bind unconditionally).
    pub struck_fingerprint: Option<String>,
    /// The refused access token a live session's fetch stamped (see
    /// [`FetchRecord::rejected_fp`]); `None` once a fetch succeeds.
    pub rejected_fingerprint: Option<String>,
    /// Staleness past [`STALE_OK_S`] is still decision-trusted when it is
    /// *deliberate*: the server is refusing fresher data (failure state), the
    /// scheduler chose the cadence (within `nextPollAt`), another collector
    /// holds a live lease, or another machine's reading is held. Capped at
    /// [`TRUST_MAX_AGE_S`] (or the 429 bound). Computed by
    /// [`UsageStore::entries`].
    pub trust_extended: bool,
    pub claim_until: Option<f64>,
    /// Until when a reading adopted from another machine (`cswap
    /// import-usage`) keeps every collector off this slot.
    pub held_until: Option<f64>,
}

impl UsageEntry {
    /// Measured within [`SERVE_TTL_S`] of `now`.
    pub fn fresh(&self, now: f64) -> bool {
        self.fresh_within(now, SERVE_TTL_S)
    }

    pub fn fresh_within(&self, now: f64, ttl: f64) -> bool {
        self.fetched_at.is_some_and(|f| now - f <= ttl)
    }

    pub fn in_backoff(&self, now: f64) -> bool {
        self.backoff_until.is_some_and(|b| now < b)
    }

    /// Whether an adopted reading's hold still keeps collectors off.
    pub fn held(&self, now: f64) -> bool {
        self.held_until.is_some_and(|h| now < h)
    }

    /// Whether this token 429'd recently enough to keep the post-429 cadence.
    ///
    /// Recency is measured from when the 429's honoured backoff *lifts*, not
    /// from the 429 itself. An hour-scale Retry-After is one long backoff
    /// with no attempt inside it, so the only 429 stamp is at the block's
    /// start; measured from the stamp, the first post-block success would see
    /// a window already elapsed, the AIMD growth and the post-429 floor would
    /// never engage, and machines sharing the token could not converge. A
    /// short (`Retry-After: 0`) block still expires normally. Bounded by
    /// [`RECENT_429_WINDOW_S`] past the anchor.
    ///
    /// The backoff anchor applies only while the live backoff is a 429's:
    /// `last429At` is never cleared, but any later failure rewrites
    /// `backoffUntil`/`lastError`, and an unrelated timeout must not re-arm
    /// the post-429 cadence.
    pub fn recent_429(&self, now: f64) -> bool {
        let Some(mut anchor) = self.last_429_at else {
            return false;
        };
        if self.last_error.as_deref() == Some("http-429")
            && let Some(b) = self.backoff_until
            && b > anchor
        {
            anchor = b;
        }
        now < anchor + RECENT_429_WINDOW_S
    }

    /// Whether another collector's bounded fetch lease is still live.
    pub fn claimed(&self, now: f64) -> bool {
        live_claim(self.claim_until, self.last_attempt_at, now)
    }

    /// [`UsageEntry::token_dead_at`] with the [`AUTH_DEAD_STRIKES`] threshold.
    pub fn token_dead(&self, stored_fp: Option<&str>) -> bool {
        self.token_dead_at(AUTH_DEAD_STRIKES, stored_fp)
    }

    /// Whether the stored credential's refresh-token lineage is provably dead.
    ///
    /// True once `invalid_grant` has recurred `threshold` times without an
    /// intervening success. Such an account is quarantined: not fetched and
    /// surfaced as "re-login needed".
    ///
    /// Strikes condemn the *generation* that was POSTed, not the slot: when
    /// the caller passes the stored credential's fingerprint and it differs
    /// from the struck one, the credential has been replaced since and the
    /// strike no longer applies. A row struck without a fingerprint binds
    /// unconditionally.
    pub fn token_dead_at(&self, threshold: i64, stored_fp: Option<&str>) -> bool {
        if self.auth_dead_strikes < threshold {
            return false;
        }
        !matches!(
            (stored_fp, self.struck_fingerprint.as_deref()),
            (Some(stored), Some(struck)) if stored != struck
        )
    }

    /// The value switch decisions run on.
    ///
    /// The sentinel wins; else `last_good` while it is recent enough to trust
    /// (within [`STALE_OK_S`], or `trust_extended`); else `None` (unknown).
    /// Display code reads `last_good`/`age_s` directly instead: it may show
    /// older data, annotated with its age.
    pub fn decision_value(&self) -> Option<Decision<'_>> {
        if let Some(s) = &self.sentinel {
            return Some(Decision::Sentinel(s));
        }
        match (&self.last_good, self.age_s) {
            (Some(usage), Some(age)) if age <= STALE_OK_S || self.trust_extended => {
                Some(Decision::Usage(usage))
            }
            _ => None,
        }
    }
}

/// Overlay a derived sentinel state on a stored entry (read model only).
pub fn with_sentinel(entry: UsageEntry, sentinel: Option<&str>) -> UsageEntry {
    match sentinel {
        None => entry,
        Some(s) => UsageEntry {
            sentinel: Some(s.into()),
            ..entry
        },
    }
}

/// Whether a collector's fetch lease on a row is still live.
///
/// `claim_until` (the fenced lease) wins when present; rows written by an
/// older process fall back to `lastAttemptAt` + [`LEGACY_CLAIM_TTL_S`]. The
/// single source of truth for claim liveness: [`UsageEntry::claimed`],
/// [`UsageStore::entries`] and the reserve eligibility must agree, or
/// concurrent collectors double-fetch. ([`UsageStore::record`] checks only the
/// fenced form.)
fn live_claim(claim_until: Option<f64>, last_attempt_at: Option<f64>, now: f64) -> bool {
    match claim_until {
        Some(until) => now < until,
        None => last_attempt_at.is_some_and(|at| now - at < LEGACY_CLAIM_TTL_S),
    }
}

/// Whether a deadline cannot have come from the bounded planner.
fn plan_oversleeps(next_poll_at: Option<f64>, poll_interval_s: Option<f64>, now: f64) -> bool {
    let Some(next) = next_poll_at else {
        return false;
    };
    let interval = poll_interval_s
        .filter(|v| *v != 0.0)
        .unwrap_or(EXHAUSTED_INTERVAL_S)
        .max(EXHAUSTED_INTERVAL_S);
    next > now + interval * (1.0 + JITTER_FRAC) + RESET_SLACK_S
}

/// Whether a row carries an obsolete reset-parked plan.
///
/// Reset-parking stored a distant reset deadline while keeping the much
/// shorter learned interval. That impossible shape is detected structurally,
/// independent of the current model selection, so changing scoped models
/// cannot leave an otherwise usable account parked until the old reset.
pub fn plan_oversleeps_interval(entry: &UsageEntry, now: f64) -> bool {
    plan_oversleeps(entry.next_poll_at, entry.poll_interval_s, now)
}

/// The due candidate least recently attempted or measured, or `None`.
///
/// Due: past its `nextPollAt` (or carrying an obsolete reset-parked plan),
/// not in failure backoff, not quarantined and not held for another machine's
/// reading ([`UsageStore::adopt`]). Sentinel accounts (api-key, no
/// credentials) have nothing to fetch. A perpetually failing account cannot
/// monopolise the slot: its backoff removes it between attempts.
///
/// The auto engine's one-alternate-per-tick pick. Least recently touched
/// wins: the later of the last attempt ([`UsageStore::reserve`] stamps it on
/// every claim) and the last measurement. A fetch-path sentinel (a live
/// session's expired or refused credential) records no measurement, plan or
/// backoff, so keyed on `fetchedAt` alone that slot would take this pick every
/// tick; keyed on the attempt it rotates to the back. An adopted reading moves
/// `fetchedAt` with no attempt, hence the later of the two. A row never
/// touched keys 0.
pub fn due_candidate<S: AsRef<str>>(
    candidates: &[S],
    entries: &BTreeMap<String, UsageEntry>,
    now: f64,
) -> Option<String> {
    let mut due: Vec<(f64, &str)> = Vec::new();
    for num in candidates {
        let num = num.as_ref();
        let Some(entry) = entries.get(num) else {
            due.push((0.0, num));
            continue;
        };
        if entry.sentinel.is_some()
            || entry.token_dead(None)
            || entry.in_backoff(now)
            || entry.held(now)
        {
            continue;
        }
        if entry.next_poll_at.is_some_and(|next| now < next)
            && !plan_oversleeps_interval(entry, now)
        {
            continue;
        }
        let touched = entry
            .fetched_at
            .unwrap_or(0.0)
            .max(entry.last_attempt_at.unwrap_or(0.0));
        due.push((touched, num));
    }
    due.into_iter()
        .min_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(b.1)))
        .map(|(_, num)| num.to_owned())
}

/// Epoch of the soonest relevant window to roll over, or `None` if unknown.
///
/// The soonest one is what matters: once it resets, usage there is zeroed
/// and the whole snapshot is obsolete. Windows without a `resets_at`
/// contribute nothing rather than a guess.
fn earliest_reset<S: AsRef<str>>(last_good: Option<&Value>, models: &[S]) -> Option<f64> {
    oauth::relevant_windows(last_good, models)
        .iter()
        .filter_map(|w| parse_reset_ts(w.resets_at.as_deref()))
        .reduce(f64::min)
}

/// Whether 429-stale `last_good` is still trustworthy for decisions:
/// `now < min(earliest relevant-window reset, fetchedAt + ceiling)`.
///
/// The *earliest* reset, not the latest: once the soonest window rolls over
/// the snapshot is obsolete, so a reset already past means untrusted outright.
/// The age ceiling ([`RATE_LIMIT_TRUST_MAX_AGE_S`]) applies whether or not a
/// reset is known, so a far-future or malformed `resets_at` is bounded too.
/// A window without `resets_at` contributes nothing, so partial metadata can
/// only tighten the bound. `models` selects the scoped windows that also
/// gate the account, matching the scheduler's view.
fn rate_limited_trust_ok<S: AsRef<str>>(
    last_good: Option<&Value>,
    age_s: Option<f64>,
    now: f64,
    models: &[S],
) -> bool {
    let Some(age) = age_s else {
        return false;
    };
    let ceiling = now + (RATE_LIMIT_TRUST_MAX_AGE_S - age);
    let bound = earliest_reset(last_good, models).map_or(ceiling, |soonest| soonest.min(ceiling));
    now < bound
}

/// The positive `rejected.retry_after_s` a reading carries.
fn rejection_retry_after(usage: Option<&Value>) -> Option<(f64, &Map<String, Value>)> {
    let rejected = usage?.get("rejected")?.as_object()?;
    let retry_after = number_like(rejected.get("retry_after_s"))?;
    (retry_after > 0.0).then_some((retry_after, rejected))
}

/// When a reading from a refused setup-token header probe (`rejected` with a
/// Retry-After, see `oauth::request_usage_via_probe`) allows the next
/// request, or `None`. Stored as `backoffUntil`, which every fetch path's
/// eligibility already honours, so no collector probes again before the
/// server's deadline. Bounded by the same park cap as a 429's ask.
fn rejection_backoff_until(usage: Option<&Value>, now: f64) -> Option<f64> {
    let (retry_after, _) = rejection_retry_after(usage)?;
    Some(now + retry_after.min(RETRY_AFTER_FLOOR_CAP_S))
}

/// Absolute end of the server's Retry-After on a confirmed probe rejection a
/// reading carries, bounded like [`rejection_backoff_until`], or `None` when
/// it is unusable or already past. For a reading taken on another machine
/// the Retry-After was relative to that machine's fetch, so only the absolute
/// `rejected.resets_at` stamp carries over. Without a positive
/// `retry_after_s` that stamp is the quota reset the probe copied from the
/// unified headers, not a deadline: the local path installs no backoff for it
/// either, so bounded polling can still observe an early grant.
fn rejection_deadline(usage: Option<&Value>, now: f64) -> Option<f64> {
    let (_, rejected) = rejection_retry_after(usage)?;
    let ts = parse_reset_ts(rejected.get("resets_at").and_then(Value::as_str))?;
    (ts > now).then(|| ts.min(now + RETRY_AFTER_FLOOR_CAP_S))
}

/// Seconds to stay in backoff after a failed fetch.
///
/// No Retry-After: the exponential curve. `Retry-After: 0` on a 429 is the
/// saturated-budget edge: at least `EDGE_BACKOFF_S`. On a non-429 (a
/// Cloudflare 503 saying "retry now") it is not that edge, which was measured
/// on the usage endpoint's 429s only, so it takes the plain curve.
///
/// A positive ask is the floor; the curve may still wait longer. Only a 429
/// ask above [`BACKOFF_CAP_S`] takes [`RETRY_AFTER_MARGIN_S`]: short asks were
/// separately measured as accurate (Retry-After 300 meant a 300 s block), and
/// the margin's evidence is hour-scale usage-endpoint blocks. An hour-scale
/// block whose *remainder* falls under the cap still takes no margin; nothing
/// local separates it from a genuine short block. `rate_limited` gates only
/// the margin, not the park bound below.
///
/// Park bound: every ask is capped by the ceiling its own arm's trust uses,
/// [`RETRY_AFTER_FLOOR_CAP_S`] for a 429 (inside
/// [`RATE_LIMIT_TRUST_MAX_AGE_S`]) and [`TRUST_MAX_AGE_S`] otherwise.
/// `classify_usage_error` parses Retry-After on any status, and Cloudflare
/// sends it on 503s: unbounded, a `Retry-After: 86400` would park the row a
/// day, and an infinite one forever. The bound caps the *park*, not the
/// blind window (un-pollable and unknown at once): the ask runs from the
/// failure while trust runs from the last success, so
/// `blind = age_at_failure - (ceiling - park)`, which is the age at failure
/// on the non-429 arm and `age - 2700` on the 429 arm. Clamping
/// `backoffUntil` to `fetchedAt + ceiling` at the call site would close it,
/// but measured over one 3600 s block that lands the retry on the deadline at
/// age 3600 and, past the ceiling, causes the request storm the trim below
/// was measured to cause.
///
/// No trim against the server's deadline either. Cutting a 429 wait back to
/// the deadline when stored trust expires first cannot salvage that trust
/// (`trust < ask` is its own precondition and the floor keeps `wait >= ask`;
/// measured: fired 35 of 180 offsets, salvaged 0), and it lands on the
/// deadline where lapses re-block (episode model, 3600 runs: blind 1148 s and
/// 1.21 requests with the trim, 550 s and 1.00 without). Nor against the
/// row's own remaining trust: `entries` decides trust from
/// `lastGood`/`fetchedAt`, which only a success writes, so a shorter wait
/// only samples the same expiry more often, one request each (measured over
/// reset offsets 1..7200 s against a 3600 s block: 3.95 requests and 73525 s
/// unknown clipped, 1.00 and 1406 s unclipped). The 429 is a request-rate
/// block over a trailing hour; every extra retry pushes out the horizon it
/// retries against.
pub fn failure_backoff_s(
    consecutive_failures: i64,
    retry_after_s: Option<f64>,
    rate_limited: bool,
) -> f64 {
    let shift = (consecutive_failures - 1).clamp(0, BACKOFF_MAX_SHIFT) as i32;
    let computed = (BACKOFF_BASE_S * 2f64.powi(shift)).min(BACKOFF_CAP_S);
    let Some(ask) = retry_after_s else {
        return computed;
    };
    if ask == 0.0 {
        if !rate_limited {
            return computed;
        }
        return computed.clamp(EDGE_BACKOFF_S, BACKOFF_CAP_S);
    }
    let mut asked = ask;
    if ask > BACKOFF_CAP_S && rate_limited {
        asked = ask + RETRY_AFTER_MARGIN_S;
    }
    let park_cap = if rate_limited {
        RETRY_AFTER_FLOOR_CAP_S
    } else {
        TRUST_MAX_AGE_S
    };
    asked.min(park_cap).max(computed)
}

// ---------------------------------------------------------------------------
// Row helpers.

fn num(row: &Map<String, Value>, key: &str) -> Option<f64> {
    number_like(row.get(key))
}

/// `int(row.get(key) or 0)`: numbers truncate, numeric strings parse,
/// anything else is 0.
fn int(row: &Map<String, Value>, key: &str) -> i64 {
    match row.get(key) {
        Some(Value::Number(n)) => n
            .as_i64()
            .unwrap_or_else(|| n.as_f64().map_or(0, |f| f.trunc() as i64)),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn string(row: &Map<String, Value>, key: &str) -> Option<String> {
    row.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// A float as a JSON number (Python keeps it a float); non-finite is null.
fn float(f: f64) -> Value {
    serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number)
}

fn opt_float(f: Option<f64>) -> Value {
    f.map_or(Value::Null, float)
}

fn opt_string(s: Option<&str>) -> Value {
    s.map_or(Value::Null, |s| Value::String(s.into()))
}

fn matches(row: Option<&Value>, identity: &SlotIdentity) -> bool {
    let Some(Value::Object(row)) = row else {
        return false;
    };
    let org_matches = match row.get("organizationUuid") {
        None => identity.1.is_empty(),
        Some(v) => v.as_str() == Some(identity.1.as_str()),
    };
    row.get("email").and_then(Value::as_str) == Some(identity.0.as_str()) && org_matches
}

fn fresh_row(identity: &SlotIdentity) -> Value {
    let mut row = Map::new();
    row.insert("email".into(), Value::String(identity.0.clone()));
    row.insert("organizationUuid".into(), Value::String(identity.1.clone()));
    Value::Object(row)
}

/// The row for `num`, replaced by a fresh one first when it belongs to
/// another identity.
fn row_for<'a>(
    rows: &'a mut Map<String, Value>,
    num: &str,
    identity: &SlotIdentity,
) -> &'a mut Map<String, Value> {
    if !matches(rows.get(num), identity) {
        rows.insert(num.into(), fresh_row(identity));
    }
    rows.get_mut(num)
        .and_then(Value::as_object_mut)
        .expect("a matching row is an object")
}

/// A random 32-hex-digit fencing id (`uuid.uuid4().hex`'s shape). The
/// standard library's hasher keys are drawn from OS randomness per process;
/// a counter and the time separate ids within one.
fn fencing_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let half = |salt: u64| {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(salt);
        h.write_u64(seq);
        h.write_u64(nanos);
        h.write_u32(std::process::id());
        h.finish()
    };
    format!("{:016x}{:016x}", half(1), half(2))
}

/// Fetch eligibility of a stored row, evaluated under the write lock (see
/// [`UsageStore::reserve`] for the caller modes and `struck_ok`).
fn row_eligible(
    row: &Map<String, Value>,
    now: f64,
    respect_plans: bool,
    repair_overslept: bool,
    struck_ok: bool,
) -> bool {
    if !struck_ok && int(row, "authDeadStrikes") >= AUTH_DEAD_STRIKES {
        return false;
    }
    if num(row, "backoffUntil").is_some_and(|b| now < b) {
        return false;
    }
    if num(row, "heldUntil").is_some_and(|h| now < h) {
        return false;
    }
    if live_claim(num(row, "claimUntil"), num(row, "lastAttemptAt"), now) {
        return false;
    }
    let stale = num(row, "fetchedAt").is_none_or(|f| now - f > SERVE_TTL_S);
    let next_poll_at = num(row, "nextPollAt");
    let poll_due = next_poll_at.is_some_and(|next| now >= next);
    let overslept =
        repair_overslept && plan_oversleeps(next_poll_at, num(row, "pollIntervalS"), now);
    if respect_plans {
        return stale && (poll_due || next_poll_at.is_none() || overslept);
    }
    if repair_overslept {
        return poll_due || (stale && (next_poll_at.is_none() || overslept));
    }
    poll_due || stale
}

// ---------------------------------------------------------------------------
// The store.

/// The `cache/usage.json` table. Every write is a read-modify-write under
/// `cache/.usage.lock`; reads take no lock (writes are atomic replaces).
///
/// Every method takes the caller's current `identities` map (slot number →
/// `(email, organizationUuid)`) and only touches rows for those slots: a row
/// whose stored identity differs is invisible to reads and replaced on write,
/// so slot reuse never serves the previous account's usage. Rows for slots
/// outside the map are left alone. A slot a method names that is missing
/// from `identities` is skipped.
#[derive(Debug, Clone)]
pub struct UsageStore {
    env: Env,
    path: PathBuf,
    lock_path: PathBuf,
}

impl UsageStore {
    /// The store in `cache_dir` (`<backup root>/cache`).
    pub fn new(env: &Env, cache_dir: &Path) -> Self {
        UsageStore {
            env: env.clone(),
            path: cache_dir.join(USAGE_FILE),
            lock_path: cache_dir.join(USAGE_LOCK_FILE),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn now(&self) -> f64 {
        oauth::epoch_secs(self.env.clock.now())
    }

    fn lock(&self) -> Result<FileLock> {
        FileLock::hold(&self.env, &self.lock_path, DEFAULT_TIMEOUT)
    }

    fn read_rows(&self) -> Map<String, Value> {
        let Ok(bytes) = std::fs::read(&self.path) else {
            return Map::new();
        };
        let Ok(Value::Object(mut raw)) = serde_json::from_slice::<Value>(&bytes) else {
            return Map::new();
        };
        // An older snapshot or a future schema: start empty.
        if number_like(raw.get("schemaVersion")) != Some(SCHEMA_VERSION as f64) {
            return Map::new();
        }
        match raw.remove("accounts") {
            Some(Value::Object(rows)) => rows,
            _ => Map::new(),
        }
    }

    fn write_rows(&self, rows: Map<String, Value>) -> Result<()> {
        let mut data = Map::new();
        data.insert("schemaVersion".into(), Value::from(SCHEMA_VERSION));
        data.insert("accounts".into(), Value::Object(rows));
        atomic_write_json(&self.env, &self.path, &data)
    }

    /// Identity-guarded snapshot for the given slots (an empty entry when the
    /// row is missing or belongs to a different account).
    ///
    /// `models` are the configured scoped-window model names; they let the
    /// 429-stale trust bound honour per-model window resets too, matching the
    /// scheduler's window view. Empty for callers that only read timestamps
    /// and last-good.
    pub fn entries<S: AsRef<str>>(
        &self,
        identities: &Identities,
        models: &[S],
    ) -> BTreeMap<String, UsageEntry> {
        let now = self.now();
        let rows = self.read_rows();
        let mut out = BTreeMap::new();
        for (slot, identity) in identities {
            let row = rows.get(slot);
            let Some(Value::Object(row)) = row.filter(|r| matches(Some(r), identity)) else {
                out.insert(slot.clone(), UsageEntry::default());
                continue;
            };
            let fetched_at = num(row, "fetchedAt");
            let last_good = row.get("lastGood").filter(|v| v.is_object()).cloned();
            let age_s = fetched_at.map(|f| now - f);
            let consecutive_failures = int(row, "consecutiveFailures");
            let next_poll_at = num(row, "nextPollAt");
            let last_attempt_at = num(row, "lastAttemptAt");
            let claim_until = num(row, "claimUntil");
            let held_until = num(row, "heldUntil");
            // A 429 throttles polling without moving the account's windows,
            // so last-good is trusted up to the earliest reset (bounded); any
            // other failure is no evidence it still holds.
            let within_ceiling = if row.get("lastError").and_then(Value::as_str) == Some("http-429")
            {
                rate_limited_trust_ok(last_good.as_ref(), age_s, now, models)
            } else {
                age_s.is_some_and(|age| age <= TRUST_MAX_AGE_S)
            };
            // Strict < mirrors due_candidate: at nextPollAt the entry is due,
            // its staleness no longer scheduler-chosen. A live claim keeps
            // trust up while another collector's result is in flight, so this
            // reader does not flip trusted → unknown (and count an unhealthy
            // tick) for those seconds. A live hold is deliberate staleness
            // too: another machine polls this account and hands over its
            // readings.
            let trust_extended = within_ceiling
                && (consecutive_failures > 0
                    || next_poll_at.is_some_and(|next| now < next)
                    || live_claim(claim_until, last_attempt_at, now)
                    || held_until.is_some_and(|h| now < h));
            out.insert(
                slot.clone(),
                UsageEntry {
                    sentinel: None,
                    last_good,
                    fetched_at,
                    age_s,
                    last_attempt_at,
                    consecutive_failures,
                    last_error: string(row, "lastError"),
                    backoff_until: num(row, "backoffUntil"),
                    next_poll_at,
                    poll_interval_s: num(row, "pollIntervalS"),
                    last_429_at: num(row, "last429At"),
                    auth_dead_strikes: int(row, "authDeadStrikes"),
                    struck_fingerprint: string(row, "struckFingerprint"),
                    rejected_fingerprint: string(row, "rejectedFingerprint"),
                    trust_extended,
                    claim_until,
                    held_until,
                },
            );
        }
        out
    }

    /// Read-modify-write rows for `nums` under the lock. A row whose stored
    /// identity mismatches is replaced with a fresh one first.
    fn mutate<'n>(
        &self,
        identities: &Identities,
        nums: impl IntoIterator<Item = &'n str>,
        mut mutator: impl FnMut(&str, &mut Map<String, Value>),
    ) -> Result<()> {
        let _lock = self.lock()?;
        let mut rows = self.read_rows();
        for slot in nums {
            let Some(identity) = identities.get(slot) else {
                continue;
            };
            mutator(slot, row_for(&mut rows, slot, identity));
        }
        self.write_rows(rows)
    }

    /// Lease the slots about to be fetched, returning their fencing ids.
    pub fn claim<S: AsRef<str>>(
        &self,
        nums: &[S],
        identities: &Identities,
    ) -> Result<BTreeMap<String, String>> {
        if nums.is_empty() {
            return Ok(BTreeMap::new());
        }
        let now = self.now();
        let claims: BTreeMap<String, String> = nums
            .iter()
            .map(|n| (n.as_ref().to_owned(), fencing_id()))
            .collect();
        self.mutate(identities, nums.iter().map(AsRef::as_ref), |slot, row| {
            row.insert("lastAttemptAt".into(), float(now));
            row.insert("claimId".into(), Value::String(claims[slot].clone()));
            row.insert("claimUntil".into(), float(now + CLAIM_TTL_S));
        })?;
        Ok(claims)
    }

    /// Atomically win the right to fetch: re-check eligibility and stamp a
    /// bounded lease in one locked pass, returning slot → fencing id.
    ///
    /// Deciding eligibility on a lock-free [`UsageStore::entries`] read and
    /// claiming separately lets two collectors both pass the check and both
    /// fetch; the re-check under the lock closes that window. Eligibility:
    /// not quarantined (dead token), not in failure backoff, not held for
    /// another machine's reading ([`UsageStore::adopt`]), not claimed within
    /// [`CLAIM_TTL_S`], and then by caller mode:
    ///
    /// - `respect_plans` (on-demand callers: list/status/switch, dashboards):
    ///   the entry must be stale (older than [`SERVE_TTL_S`]) *and* poll-due
    ///   (past `nextPollAt`, or no plan yet). With `repair_overslept`, a
    ///   structurally obsolete reset-parked plan is due too, re-checked under
    ///   this lock.
    /// - otherwise (the auto engine's deliberate schedule): poll-due *or*
    ///   stale. A due entry may be re-fetched inside the serve TTL (that is
    ///   how the bounded urgent cadence beats the TTL), and an escalation
    ///   refresh may fetch a not-yet-due candidate. With `repair_overslept`
    ///   this is the non-escalating scheduler mode: due plans and stale
    ///   impossible plans win, valid future plans do not.
    ///
    /// `struck_ok` names slots the dead-token gate does not hold back: the
    /// caller found a login for them other than the struck generation and
    /// will save it before it fetches. Every other gate still applies, and
    /// the strike itself is left for the outcome to clear.
    pub fn reserve<S: AsRef<str>, T: AsRef<str>>(
        &self,
        nums: &[S],
        identities: &Identities,
        respect_plans: bool,
        repair_overslept: bool,
        struck_ok: &[T],
    ) -> Result<BTreeMap<String, String>> {
        if nums.is_empty() {
            return Ok(BTreeMap::new());
        }
        let struck_ok: BTreeSet<&str> = struck_ok.iter().map(AsRef::as_ref).collect();
        let now = self.now();
        let mut won = BTreeMap::new();
        let _lock = self.lock()?;
        let mut rows = self.read_rows();
        for slot in nums {
            let slot = slot.as_ref();
            let Some(identity) = identities.get(slot) else {
                continue;
            };
            let existing = matches(rows.get(slot), identity);
            let row = row_for(&mut rows, slot, identity);
            if existing
                && !row_eligible(
                    row,
                    now,
                    respect_plans,
                    repair_overslept,
                    struck_ok.contains(slot),
                )
            {
                continue;
            }
            let claim_id = fencing_id();
            row.insert("lastAttemptAt".into(), float(now));
            row.insert("claimId".into(), Value::String(claim_id.clone()));
            row.insert("claimUntil".into(), float(now + CLAIM_TTL_S));
            won.insert(slot.to_owned(), claim_id);
        }
        if !won.is_empty() {
            self.write_rows(rows)?;
        }
        Ok(won)
    }

    /// Merge outcomes, fenced by the leases that produced them.
    ///
    /// A late writer whose lease or slot identity was replaced is ignored
    /// without touching the newer row. Success and failure are mutually
    /// exclusive writers: success resets the failure fields, failure never
    /// touches `lastGood`/`fetchedAt`. A supplied success plan commits in the
    /// same transaction as its measurement, so no collector can slip into a
    /// record → replan gap. Sentinel records clear only the claim and are
    /// otherwise not persisted, save the refused credential stamp one may
    /// carry. Unfenced callers (`claims` `None`) defer to a live lease but
    /// never to an expired one. Returns the accepted slots.
    pub fn record(
        &self,
        outcomes: &BTreeMap<String, FetchRecord>,
        identities: &Identities,
        claims: Option<&BTreeMap<String, String>>,
        plans: Option<&BTreeMap<String, PollPlan>>,
    ) -> Result<BTreeSet<String>> {
        let mut accepted = BTreeSet::new();
        if outcomes.is_empty() {
            return Ok(accepted);
        }
        let now = self.now();
        let _lock = self.lock()?;
        let mut rows = self.read_rows();
        for (slot, rec) in outcomes {
            let Some(identity) = identities.get(slot) else {
                continue;
            };
            let row = rows.get(slot.as_str());
            if let Some(claims) = claims {
                let held = row.and_then(|r| r.get("claimId")).and_then(Value::as_str);
                match claims.get(slot) {
                    Some(expected) if matches(row, identity) && held == Some(expected) => {}
                    _ => continue,
                }
            } else if let Some(Value::Object(r)) = row {
                // Only a live lease defers an unfenced writer; a crashed
                // claimer's leftover ticket must age out, not block forever.
                if r.get("claimId").is_some_and(|c| !c.is_null())
                    && now < num(r, "claimUntil").unwrap_or(0.0)
                {
                    continue;
                }
            }
            let row = row_for(&mut rows, slot, identity);
            accepted.insert(slot.clone());
            apply_outcome(row, rec, plans.and_then(|p| p.get(slot)), now);
        }
        if !accepted.is_empty() {
            self.write_rows(rows)?;
        }
        Ok(accepted)
    }

    /// Merge measurements another machine took for the same accounts.
    ///
    /// `readings` maps slot → `(usage, age_s)`: the usage in the shape
    /// `oauth::build_usage_result` produces, and how old that measurement was
    /// when handed over. An age rather than a timestamp, so the two machines'
    /// clocks never have to agree: `fetchedAt` becomes `now - age_s` on this
    /// store's clock.
    ///
    /// A reading replaces `lastGood` only when it is newer than the stored
    /// one, so this machine's own measurement is never downgraded. Fetch
    /// state (failures, backoff, poll plan, claim) is left alone: it
    /// describes this machine's own requests, and a fetch already in flight
    /// still records normally. The exception is a confirmed probe
    /// rejection's deadline ([`rejection_deadline`]): the server's refusal
    /// binds the account on every machine, so an adopted one extends
    /// `backoffUntil`, never shortening a later one.
    ///
    /// `hold_s` stamps `heldUntil`: no collector fetches the slot before
    /// then, and its last-good stays decision-trusted meanwhile. The hold
    /// never runs past the stored reading's earliest window reset, scoped
    /// windows included, nor past [`TRUST_MAX_AGE_S`] from the stored
    /// measurement, so a slot cannot sit unfetched on data too old to act on,
    /// and a producer that stops renewing it gets ordinary collection back
    /// when it lapses. The latest hold replaces an earlier one, so 0 lifts
    /// it; `None` leaves it as it is. Returns the slots whose `lastGood` was
    /// replaced.
    pub fn adopt(
        &self,
        readings: &BTreeMap<String, (Value, f64)>,
        identities: &Identities,
        hold_s: Option<f64>,
    ) -> Result<BTreeSet<String>> {
        let mut adopted = BTreeSet::new();
        if readings.is_empty() {
            return Ok(adopted);
        }
        let now = self.now();
        self.mutate(
            identities,
            readings.keys().map(String::as_str),
            |slot, row| {
                let (usage, age_s) = &readings[slot];
                let fetched_at = now - age_s.max(0.0);
                let mut stored = num(row, "fetchedAt");
                if stored.is_none_or(|s| fetched_at > s) {
                    row.insert("lastGood".into(), usage.clone());
                    row.insert("fetchedAt".into(), float(fetched_at));
                    stored = Some(fetched_at);
                    adopted.insert(slot.to_owned());
                    if let Some(deadline) = rejection_deadline(Some(usage), now)
                        && num(row, "backoffUntil").is_none_or(|current| deadline > current)
                    {
                        row.insert("backoffUntil".into(), float(deadline));
                    }
                }
                let Some(hold_s) = hold_s else {
                    return;
                };
                let stored = stored.expect("set above when absent");
                let mut held_until = (now + hold_s).min(stored + TRUST_MAX_AGE_S);
                // Every scoped window, not only the models this machine watches:
                // the store does not know them, and a hold lifted early costs
                // one fetch at most.
                if let Some(reset_at) = earliest_reset(row.get("lastGood"), &["all"]) {
                    held_until = held_until.min(reset_at);
                }
                if held_until > now {
                    row.insert("heldUntil".into(), float(held_until));
                } else {
                    row.shift_remove("heldUntil");
                }
            },
        )?;
        Ok(adopted)
    }

    /// Persist the scheduler's per-slot `(nextPollAt, pollIntervalS)`.
    pub fn set_poll_plan(
        &self,
        plans: &BTreeMap<String, PollPlan>,
        identities: &Identities,
    ) -> Result<()> {
        if plans.is_empty() {
            return Ok(());
        }
        self.mutate(identities, plans.keys().map(String::as_str), |slot, row| {
            let (next_poll_at, interval) = plans[slot];
            row.insert("nextPollAt".into(), opt_float(next_poll_at));
            row.insert("pollIntervalS".into(), opt_float(interval));
        })
    }

    /// Lift the dead-token quarantine for slots whose credential was
    /// refreshed.
    ///
    /// Called after a re-login/add rewrites a slot's stored credential: the
    /// strike count (and the failure/backoff state riding with it) no longer
    /// reflects reality, and the account must become fetch-eligible so the
    /// next pass can prove the new token good.
    ///
    /// Without `claims` the row's lease goes with the strike: the caller
    /// replaced the credential itself, and a fetch still in flight on the old
    /// one must not record.
    ///
    /// A collector passes `claims`, the slot → lease ids it holds itself
    /// (empty when none). It clears on what it read, so it must not take a
    /// row away from a fetch in flight:
    ///
    /// - a slot named in `claims` is cleared only while that lease is still
    ///   the row's, and the lease is kept: [`UsageStore::record`] then
    ///   accepts the holder's outcome, and a failure's backoff is the row's
    ///   own;
    /// - any other slot is cleared only when it still carries a strike and no
    ///   live lease is on it. Under a lease, the holder clears it, or a later
    ///   pass does once the lease has ended. With no strike left, someone
    ///   else cleared it since the caller looked, and the failure state on the
    ///   row belongs to a newer fetch.
    ///
    /// Returns the slots cleared.
    pub fn clear_dead_token<S: AsRef<str>>(
        &self,
        nums: &[S],
        identities: &Identities,
        claims: Option<&BTreeMap<String, String>>,
    ) -> Result<BTreeSet<String>> {
        let mut cleared = BTreeSet::new();
        if nums.is_empty() {
            return Ok(cleared);
        }
        let now = self.now();
        self.mutate(identities, nums.iter().map(AsRef::as_ref), |slot, row| {
            match claims {
                None => {
                    row.insert("claimId".into(), Value::Null);
                    row.insert("claimUntil".into(), float(0.0));
                }
                Some(claims) => match claims.get(slot) {
                    Some(mine) => {
                        if row.get("claimId").and_then(Value::as_str) != Some(mine.as_str()) {
                            return;
                        }
                    }
                    None => {
                        if int(row, "authDeadStrikes") == 0
                            || live_claim(num(row, "claimUntil"), num(row, "lastAttemptAt"), now)
                        {
                            return;
                        }
                    }
                },
            }
            cleared.insert(slot.to_owned());
            row.insert("authDeadStrikes".into(), Value::from(0));
            row.insert("struckFingerprint".into(), Value::Null);
            row.insert("consecutiveFailures".into(), Value::from(0));
            row.insert("lastError".into(), Value::Null);
            row.insert("backoffUntil".into(), Value::Null);
        })?;
        Ok(cleared)
    }
}

/// Apply one accepted outcome to its row (see [`UsageStore::record`]).
fn apply_outcome(
    row: &mut Map<String, Value>,
    rec: &FetchRecord,
    plan: Option<&PollPlan>,
    now: f64,
) {
    row.insert("claimId".into(), Value::Null);
    row.insert("claimUntil".into(), float(0.0));
    if rec.sentinel.is_some() {
        if let Some(fp) = &rec.rejected_fp {
            row.insert("rejectedFingerprint".into(), Value::String(fp.clone()));
        }
        return;
    }
    row.insert("lastAttemptAt".into(), float(now));
    match &rec.error {
        None => {
            row.insert("lastGood".into(), rec.usage.clone().unwrap_or(Value::Null));
            row.insert("fetchedAt".into(), float(now));
            if let Some((next_poll_at, interval)) = plan {
                row.insert("nextPollAt".into(), opt_float(*next_poll_at));
                row.insert("pollIntervalS".into(), opt_float(*interval));
            }
            row.insert("consecutiveFailures".into(), Value::from(0));
            row.insert("lastError".into(), Value::Null);
            // A confirmed probe rejection's Retry-After is a deadline no
            // collector may fetch before.
            row.insert(
                "backoffUntil".into(),
                opt_float(rejection_backoff_until(rec.usage.as_ref(), now)),
            );
            row.insert("rejectedFingerprint".into(), Value::Null);
            // A success proves the token alive.
            row.insert("authDeadStrikes".into(), Value::from(0));
        }
        Some(error) => {
            let failures = int(row, "consecutiveFailures").saturating_add(1);
            row.insert("consecutiveFailures".into(), Value::from(failures));
            row.insert("lastError".into(), Value::String(error.clone()));
            let rate_limited = error == "http-429";
            if rate_limited {
                // Kept across later successes: see UsageEntry::last_429_at.
                row.insert("last429At".into(), float(now));
            }
            row.insert(
                "backoffUntil".into(),
                float(now + failure_backoff_s(failures, rec.retry_after_s, rate_limited)),
            );
            // Only a permanent-auth failure advances the dead-token count; a
            // transient error is no evidence either way and must not reset a
            // real tally.
            if PERMANENT_AUTH_ERRORS.contains(&error.as_str()) {
                let strikes = int(row, "authDeadStrikes").saturating_add(1);
                row.insert("authDeadStrikes".into(), Value::from(strikes));
                // Always overwritten: a strike without a fingerprint must
                // bind unconditionally, not inherit an earlier, already
                // healed strike's fingerprint.
                row.insert(
                    "struckFingerprint".into(),
                    opt_string(rec.struck_fp.as_deref()),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests;
