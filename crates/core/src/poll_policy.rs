//! Cadence policy for the `/api/oauth/usage` endpoint — every number in one
//! place. Ports `poll_policy.py`.
//!
//! The endpoint enforces a budget on non-first-party clients: a **~60-minute
//! window of ~28-30 requests per identity × UA-class** (measured 2026-07-11,
//! two runs: a rested identity admitted 30 requests before the first 429; the
//! post-drain 429 oscillation ended exactly when the drain burst aged 60
//! minutes; steady 1/180 s polling then ran 96 minutes from a rested window
//! with zero 429s). It is NOT a bucket with a refill rate: capacity returns
//! only as old requests age out of the trailing hour, so a burst saturates
//! the identity for up to a full hour — pausing does not restore headroom
//! early.
//!
//! What that identity is depends on which 429 regime the org is on — the two
//! regimes coexist across orgs (see the Retry-After discussion in
//! `usage_store`). Under the fixed-deadline regime it is the **account/org**
//! (measured 2026-07-28: a freshly minted token was blocked 135 s after issue,
//! which a per-token counter cannot produce). Under the saturated-edge
//! (`Retry-After: 0`) regime it is the **access token** (measured 2026-07-29:
//! at saturation, a freshly minted token of the same lineage was admitted
//! while the old token stayed blocked, requests interleaved). Plan for the
//! account-scoped case — it is the conservative one: re-authenticating cannot
//! be relied on to clear a block, and two machines holding different tokens
//! for one account may share one budget, which is what
//! [`POST_429_BACKOFF_MULT`] exists to converge.
//!
//! Error bars: the horizon is bracketed to ~55-64 minutes from a single
//! transition event, the exact edge algorithm (likely a Cloudflare
//! sliding-window approximation) is undocumented, and Anthropic can retune it
//! any day — so the constants lean only on the robust parts: a sustained rate
//! safely under the cap, and an ~hour recovery horizon. The budget target is
//! an **average of at most ~1 request / 3 minutes** (20/hour vs the ~28-30/
//! hour cap), leaving ~8-10 requests/hour of headroom for manual commands,
//! wake-from-sleep catch-up, and the bounded urgent mode below.
//!
//! Health invariant to watch in the logs: steady state shows zero http-429. A
//! post-burst 429 does NOT reliably clear at its stated horizon: measured over
//! one machine's full log (2026-08-03; it ages as the log grows, so re-derive
//! it with the method recorded at `usage_store::RETRY_AFTER_MARGIN_S`), 20 of
//! 35 lapsed blocks re-blocked within 900 s of their own deadline (+2 s..+887
//! s), each for a fresh full hour. That is why the wait is Retry-After plus
//! `usage_store::RETRY_AFTER_MARGIN_S` and not Retry-After alone. What would
//! mean this model needs revisiting is a 429 episode at modest rates that
//! outlasts an hour *past* that margin.
//!
//! Plans computed here are persisted per account in the usage store
//! (`nextPollAt`/`pollIntervalS`) by whichever collector fetched, so every
//! surface — `cswap list`, the TUI, the menu bar, the auto engine — inherits
//! the same cadence no matter how often it repaints.
//!
//! If a future probe revises the measured shape, adjust the constants in this
//! module only.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};

use serde_json::{Map, Value};

use crate::lines::window_line;
use crate::oauth::{self, IsoTime, parse_isoformat};

/// Freshness floor shared by every collector: an entry younger than this is
/// served from the store without any fetch, so the maximum sustained rate on
/// one token is 1/SERVE_TTL_S regardless of how many surfaces are open.
pub const SERVE_TTL_S: f64 = 180.0;

/// Normal cadence floor — movement can halve an interval down to this, never below.
pub const MIN_INTERVAL_S: f64 = 180.0;

/// Urgent mode: the ACTIVE account, with some window that ROSE this poll to
/// within [`ESCALATION_MARGIN_PCT`] of its own switch line (actually burning
/// toward a limit — a window dropping into the band just gained room).
/// Judged per window rather than on the binding max: a 5h window closing on
/// its line under a flat, higher weekly window is exactly the burn a
/// max-only rule is blind to. Bounded by construction: either the line is
/// crossed (the engine switches away) or the rise stops (the next poll
/// decays back to [`MIN_INTERVAL_S`]) — worst case margin/movement-delta ≈
/// 15 polls per episode, inside the measured ~28-30 request rolling-hour
/// window; overshoot on top of steady traffic is absorbed by the post-429
/// floor below.
pub const URGENT_INTERVAL_S: f64 = 60.0;

/// Decay ceilings for an account whose usage is not moving: the active
/// account stays reasonably fresh, an idle alternate drifts out to ten minutes.
pub const ACTIVE_MAX_INTERVAL_S: f64 = 300.0;
pub const CANDIDATE_DEFAULT_INTERVAL_S: f64 = 300.0;
pub const CANDIDATE_MAX_INTERVAL_S: f64 = 600.0;

/// Exhaustion is stable enough to poll slowly, but not to stop polling until
/// a reported reset. Quota grants and provider-side corrections can make an
/// account usable before that timestamp, and decision-grade status must not
/// age into "unavailable" while the scheduler is deliberately waiting.
/// Ten-minute polling (six requests/hour) stays below the measured budget and
/// detects recovery promptly; a nearer reported reset still pulls the next
/// poll forward.
pub const EXHAUSTED_INTERVAL_S: f64 = 600.0;

/// An account whose binding (max) pct moved at least this much between polls
/// is being consumed somewhere (this machine, another PC, session mode) →
/// tighten; an unmoved one backs off toward its ceiling. Urgent mode reads
/// the same delta per window, rising only.
pub const MOVEMENT_DELTA_PCT: f64 = 1.0;

/// ±fraction applied to each scheduled interval so independent processes
/// (watch + menu bar + auto) drift apart instead of fetching in lockstep.
pub const JITTER_FRAC: f64 = 0.1;

/// Reaction to a 429 with `Retry-After: 0` (the saturated-window edge): probe
/// at most every 5 minutes (≤12/hour) so aging-out — up to ~30/hour —
/// outpaces the probing (used by the usage store's failure backoff)...
pub const EDGE_BACKOFF_S: f64 = 300.0;
/// ...and while any 429 was seen on the token within this window, floor the
/// planned cadence here so freed capacity accumulates instead of being
/// re-spent. The window matches the saturation horizon: a full trailing hour
/// takes up to 60 minutes to age out.
pub const POST_429_MIN_INTERVAL_S: f64 = 360.0;
pub const RECENT_429_WINDOW_S: f64 = 3600.0;

/// AIMD on a contended budget. The budget is shared across every machine
/// polling the same account (under the account-scoped regime a machine with
/// its own token is no less a competitor), none of them can see the others,
/// and the endpoint exposes no remaining-request count — only a Retry-After
/// once already blocked. So while 429s recur, each successful poll
/// multiplicatively grows the interval (×POST_429_BACKOFF_MULT) toward
/// [`POST_429_MAX_INTERVAL_S`] — wider than the normal candidate ceiling so
/// several machines can each back off far enough that their combined rate
/// fits under the budget. Movement (a real success run with no recent 429)
/// decays it back down. TCP-style congestion control: the budget gets
/// fair-shared by reaction alone, with no machine count or shared state.
pub const POST_429_BACKOFF_MULT: f64 = 1.5;
pub const POST_429_MAX_INTERVAL_S: f64 = 1800.0;

/// The engine escalates to a full candidate refresh when any of the active
/// account's windows is within this margin of its own switch line (decision
/// policy, but the urgent-mode cadence keys on the same band, so it lives
/// with the cadence numbers).
pub const ESCALATION_MARGIN_PCT: f64 = 15.0;

/// Never schedule a poll later than a known window reset (+ slack): stored
/// usage is obsolete the moment the window rolls over.
pub const RESET_SLACK_S: f64 = 60.0;

/// The header probe's per-model request (`usage.fableProbe`) stops once that
/// model's weekly bucket is spent: usage only rises within a window, so until
/// the bucket resets another request can only be refused or billed to usage
/// credits. Unlike the account-level poll, which keeps a slow cadence at
/// exhaustion to notice an early grant, this pause is complete, because a
/// request on credits costs money the user did not agree to spend; the price
/// is that a bucket Anthropic resets early reads as spent until its
/// advertised reset. A spent response that names neither a reset nor a
/// Retry-After is asked about again after SCOPED_PROBE_RETRY_S, and no
/// deadline further away than a weekly bucket's own period is honoured.
pub const SCOPED_PROBE_RETRY_S: f64 = 3600.0;
pub const SCOPED_PROBE_MAX_PAUSE_S: f64 = 7.0 * 86400.0;

/// Utilization of the binding (worst) relevant window, or `None`.
pub fn binding_pct<S: AsRef<str>>(usage: Option<&Value>, models: &[S]) -> Option<f64> {
    oauth::account_headroom(usage, models).map(|h| 100.0 - h)
}

/// Epoch when the last of the ≥100% relevant windows resets (the account is
/// usable again).
pub fn limiting_reset_ts<S: AsRef<str>>(usage: Option<&Value>, models: &[S]) -> Option<f64> {
    oauth::relevant_windows(usage, models)
        .iter()
        .filter(|w| w.pct >= 100.0)
        .filter_map(|w| parse_reset_ts(w.resets_at.as_deref()))
        .reduce(f64::max)
}

/// Epoch of the next relevant-window reset ahead of `now`, any utilization.
pub fn earliest_future_reset_ts<S: AsRef<str>>(
    usage: Option<&Value>,
    now: f64,
    models: &[S],
) -> Option<f64> {
    oauth::relevant_windows(usage, models)
        .iter()
        .filter_map(|w| parse_reset_ts(w.resets_at.as_deref()))
        .filter(|ts| *ts > now)
        .reduce(f64::min)
}

/// An ISO reset time as epoch seconds; one without a UTC offset is read as
/// local time, as Python's `.timestamp()` does.
pub fn parse_reset_ts(resets_at: Option<&str>) -> Option<f64> {
    let s = resets_at.filter(|s| !s.is_empty())?;
    parse_isoformat(s).as_ref().and_then(IsoTime::timestamp)
}

fn parse_reset_value(v: Option<&Value>) -> Option<f64> {
    parse_reset_ts(v?.as_str())
}

/// Epoch before which a per-model bucket just read as spent is not probed
/// again.
///
/// The server's Retry-After when the refusal carried a positive one, else the
/// bucket's reset, else [`SCOPED_PROBE_RETRY_S`] from now. Never past the
/// bucket's reset (the stored row describes nothing after it) and never more
/// than [`SCOPED_PROBE_MAX_PAUSE_S`] away.
pub fn scoped_probe_after(now: f64, resets_at: Option<&str>, retry_after_s: Option<f64>) -> f64 {
    let reset_ts = parse_reset_ts(resets_at);
    let mut until = match (retry_after_s, reset_ts) {
        (Some(r), _) if r > 0.0 => now + r,
        (_, Some(reset)) => reset,
        _ => now + SCOPED_PROBE_RETRY_S,
    };
    if let Some(reset) = reset_ts {
        until = until.min(reset);
    }
    until.min(now + SCOPED_PROBE_MAX_PAUSE_S)
}

/// Whether a stored per-model row is still kept in place of a new probe.
///
/// True while its `probe_after` ([`scoped_probe_after`]) lies ahead and its
/// own reset has not passed. A deadline more than [`SCOPED_PROBE_MAX_PAUSE_S`]
/// away is not one this module writes (a reading imported from another
/// machine can carry anything), so it pauses nothing.
pub fn scoped_probe_paused(row: &Map<String, Value>, now: f64) -> bool {
    let Some(until) = parse_reset_value(row.get("probe_after")) else {
        return false;
    };
    if !(now < until && until <= now + SCOPED_PROBE_MAX_PAUSE_S) {
        return false;
    }
    parse_reset_value(row.get("resets_at")).is_none_or(|reset| now < reset)
}

/// A uniform number in [0, 1) for jitter. Seeded per call from the standard
/// library's randomly keyed hasher, which is all jitter needs.
pub fn random_unit() -> f64 {
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64),
    );
    (h.finish() >> 11) as f64 / (1u64 << 53) as f64
}

/// What [`plan_after_fetch`] plans from.
#[derive(Debug, Clone, Copy)]
pub struct PlanInput<'a, S: AsRef<str>> {
    pub prev_interval_s: Option<f64>,
    pub prev_usage: Option<&'a Value>,
    pub new_usage: Option<&'a Value>,
    pub is_active: bool,
    pub threshold: f64,
    pub models: &'a [S],
    pub recent_429: bool,
    pub now: f64,
    pub weekly_threshold: Option<f64>,
}

/// `(next_poll_at, interval_s)` for an account just fetched successfully.
///
/// Movement (binding pct changed ≥ [`MOVEMENT_DELTA_PCT`] since the previous
/// poll) halves the interval, floored at [`MIN_INTERVAL_S`] — or drops to
/// [`URGENT_INTERVAL_S`] when one of the active account's windows rose by
/// that much into the escalation band under its own line (`threshold` for
/// the 5h window, `weekly_threshold` when set for the weekly ones). No
/// movement backs off ×1.5 toward the account's ceiling; unknown utilization
/// uses the default. A recent 429 on this token floors the cadence at
/// [`POST_429_MIN_INTERVAL_S`] (and suppresses urgent mode) until
/// [`RECENT_429_WINDOW_S`] has passed. The scheduled time gets
/// [`JITTER_FRAC`] noise from `rng` (uniform in [0, 1); [`random_unit`] in
/// production), and is never later than the account's next window reset (+
/// [`RESET_SLACK_S`]). An at-limit account keeps a bounded slow poll instead
/// of sleeping until that reset, so an early provider-side quota grant is
/// observed and its decision-grade status stays current.
pub fn plan_after_fetch<S: AsRef<str>>(
    input: &PlanInput<'_, S>,
    rng: &mut dyn FnMut() -> f64,
) -> (f64, f64) {
    let models = input.models;
    let default = if input.is_active {
        MIN_INTERVAL_S
    } else {
        CANDIDATE_DEFAULT_INTERVAL_S
    };
    let ceiling = if input.is_active {
        ACTIVE_MAX_INTERVAL_S
    } else {
        CANDIDATE_MAX_INTERVAL_S
    };
    let base = input
        .prev_interval_s
        .filter(|v| *v != 0.0)
        .unwrap_or(default);
    let prev_pct = binding_pct(input.prev_usage, models);
    let new_pct = binding_pct(input.new_usage, models);
    let mut interval = match (prev_pct, new_pct) {
        (Some(p), Some(n)) if (n - p).abs() >= MOVEMENT_DELTA_PCT => MIN_INTERVAL_S.max(base / 2.0),
        // Floored so a sub-floor base (urgent mode's 60 s) snaps straight
        // back to the normal cadence once movement stops, instead of
        // decaying through 90 s/135 s polls the budget never intended.
        (Some(_), Some(_)) => ceiling.min(MIN_INTERVAL_S.max(base * 1.5)),
        _ => default,
    };
    // Per window, by label, rising only: the window that matters for a switch
    // may not be the max (5h climbing under a flat higher 7d), and a window
    // that just dropped into the band is a rollover, not a burn.
    let prev_pcts: HashMap<String, f64> = oauth::relevant_windows(input.prev_usage, models)
        .into_iter()
        .map(|w| (w.label, w.pct))
        .collect();
    let rising_in_band = oauth::relevant_windows(input.new_usage, models)
        .iter()
        .any(|w| {
            prev_pcts.get(&w.label).is_some_and(|prev| {
                w.pct - prev >= MOVEMENT_DELTA_PCT
                    && w.pct
                        >= window_line(&w.label, input.threshold, input.weekly_threshold)
                            - ESCALATION_MARGIN_PCT
            })
        });
    if input.is_active && rising_in_band && !input.recent_429 {
        interval = URGENT_INTERVAL_S;
    }
    if input.recent_429 {
        // AIMD: grow the interval multiplicatively from the last one toward
        // the wider 429 ceiling, so machines sharing a contended token each
        // retreat until their combined rate fits the budget. Floored at
        // POST_429_MIN_INTERVAL_S for the first 429.
        let increased = (base * POST_429_BACKOFF_MULT).max(POST_429_MIN_INTERVAL_S);
        interval = POST_429_MAX_INTERVAL_S.min(interval.max(increased));
    }

    let exhausted = oauth::account_headroom(input.new_usage, models).is_some_and(|h| h <= 0.0);
    if exhausted {
        // Keep probing exhausted accounts: Anthropic can grant or reset quota
        // before the advertised timestamp. A wider post-429 interval chosen
        // by congestion control is kept.
        interval = interval.max(EXHAUSTED_INTERVAL_S);
    }

    let mut next_poll = input.now + interval * (1.0 + JITTER_FRAC * (2.0 * rng() - 1.0));
    if exhausted {
        if let Some(reset) = limiting_reset_ts(input.new_usage, models)
            && reset > input.now
        {
            next_poll = next_poll.min(reset + RESET_SLACK_S);
        }
    } else if let Some(reset) = earliest_future_reset_ts(input.new_usage, input.now, models) {
        next_poll = next_poll.min(reset + RESET_SLACK_S);
    }
    (next_poll, interval)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: f64 = 1_000_000.0;
    const NO_MODELS: &[&str] = &[];

    fn usage(pct: f64) -> Value {
        json!({"five_hour": {"pct": pct}, "seven_day": {"pct": 0.0}})
    }

    fn usage_reset(pct: f64, resets_at: &str) -> Value {
        json!({"five_hour": {"pct": pct, "resets_at": resets_at}, "seven_day": {"pct": 0.0}})
    }

    fn usage7(pct5: f64, pct7: f64) -> Value {
        json!({"five_hour": {"pct": pct5}, "seven_day": {"pct": pct7}})
    }

    #[derive(Clone)]
    struct P {
        prev_interval_s: Option<f64>,
        prev_usage: Option<Value>,
        new_usage: Option<Value>,
        is_active: bool,
        threshold: f64,
        models: Vec<&'static str>,
        recent_429: bool,
        weekly_threshold: Option<f64>,
        rng: f64,
    }

    impl Default for P {
        fn default() -> Self {
            P {
                prev_interval_s: None,
                prev_usage: None,
                new_usage: Some(usage(10.0)),
                is_active: false,
                threshold: 90.0,
                models: Vec::new(),
                recent_429: false,
                weekly_threshold: None,
                // The rng midpoint: jitter factor exactly 1.0.
                rng: 0.5,
            }
        }
    }

    fn plan(p: P) -> (f64, f64) {
        let input = PlanInput {
            prev_interval_s: p.prev_interval_s,
            prev_usage: p.prev_usage.as_ref(),
            new_usage: p.new_usage.as_ref(),
            is_active: p.is_active,
            threshold: p.threshold,
            models: &p.models,
            recent_429: p.recent_429,
            now: NOW,
            weekly_threshold: p.weekly_threshold,
        };
        plan_after_fetch(&input, &mut || p.rng)
    }

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-6 * b.abs().max(1.0)
    }

    // Interval adaptation.

    #[test]
    fn first_fetch_uses_defaults() {
        assert_eq!(
            plan(P {
                is_active: true,
                ..P::default()
            })
            .1,
            MIN_INTERVAL_S
        );
        assert_eq!(plan(P::default()).1, CANDIDATE_DEFAULT_INTERVAL_S);
    }

    #[test]
    fn unmoved_decays_toward_the_ceiling() {
        let prev = Some(usage(10.0));
        let p = |interval, active| P {
            prev_interval_s: Some(interval),
            prev_usage: prev.clone(),
            is_active: active,
            ..P::default()
        };
        assert_eq!(plan(p(300.0, false)).1, 450.0);
        assert_eq!(plan(p(500.0, false)).1, CANDIDATE_MAX_INTERVAL_S);
        assert_eq!(plan(p(250.0, true)).1, ACTIVE_MAX_INTERVAL_S);
    }

    #[test]
    fn movement_halves_floored_at_min() {
        let p = |interval| P {
            prev_interval_s: Some(interval),
            prev_usage: Some(usage(10.0)),
            new_usage: Some(usage(15.0)),
            ..P::default()
        };
        assert_eq!(plan(p(600.0)).1, 300.0);
        assert_eq!(plan(p(200.0)).1, MIN_INTERVAL_S);
    }

    #[test]
    fn sub_delta_wiggle_is_not_movement() {
        let (_, interval) = plan(P {
            prev_interval_s: Some(300.0),
            prev_usage: Some(usage(10.0)),
            new_usage: Some(usage(10.5)),
            ..P::default()
        });
        assert_eq!(interval, 450.0);
    }

    #[test]
    fn unknown_pct_uses_the_default() {
        let (_, interval) = plan(P {
            prev_interval_s: Some(600.0),
            new_usage: None,
            ..P::default()
        });
        assert_eq!(interval, CANDIDATE_DEFAULT_INTERVAL_S);
    }

    // Urgent mode.

    fn urgent() -> P {
        P {
            prev_interval_s: Some(MIN_INTERVAL_S),
            prev_usage: Some(usage(78.0)),
            new_usage: Some(usage(82.0)), // moving, inside the 75..90 band
            is_active: true,
            threshold: 90.0,
            ..P::default()
        }
    }

    #[test]
    fn active_moving_in_band_goes_urgent() {
        assert_eq!(plan(urgent()).1, URGENT_INTERVAL_S);
    }

    #[test]
    fn candidate_never_goes_urgent() {
        assert_eq!(
            plan(P {
                is_active: false,
                ..urgent()
            })
            .1,
            MIN_INTERVAL_S
        );
    }

    #[test]
    fn no_movement_no_urgency() {
        let (_, interval) = plan(P {
            new_usage: Some(usage(78.0)),
            ..urgent()
        });
        assert!(interval > URGENT_INTERVAL_S);
    }

    #[test]
    fn below_the_band_no_urgency() {
        let (_, interval) = plan(P {
            prev_usage: Some(usage(40.0)),
            new_usage: Some(usage(50.0)),
            ..urgent()
        });
        assert_eq!(interval, MIN_INTERVAL_S);
    }

    #[test]
    fn recent_429_suppresses_urgency() {
        assert_eq!(
            plan(P {
                recent_429: true,
                ..urgent()
            })
            .1,
            POST_429_MIN_INTERVAL_S
        );
    }

    #[test]
    fn urgent_then_unmoved_snaps_back_to_the_floor() {
        let (_, interval) = plan(P {
            prev_interval_s: Some(URGENT_INTERVAL_S),
            new_usage: Some(usage(78.0)),
            ..urgent()
        });
        assert_eq!(interval, MIN_INTERVAL_S);
    }

    // Post-429 floor and AIMD.

    #[test]
    fn recent_429_floors_the_cadence() {
        let (_, interval) = plan(P {
            recent_429: true,
            prev_usage: Some(usage(10.0)),
            ..P::default()
        });
        assert!(interval >= POST_429_MIN_INTERVAL_S);
    }

    #[test]
    fn slower_learned_cadence_survives_the_floor() {
        let (_, interval) = plan(P {
            recent_429: true,
            prev_interval_s: Some(590.0),
            prev_usage: Some(usage(10.0)),
            ..P::default()
        });
        assert!(approx(interval, 590.0 * POST_429_BACKOFF_MULT));
        assert!(interval > POST_429_MIN_INTERVAL_S);
    }

    #[test]
    fn recent_429_multiplicatively_increases_from_prev() {
        let (_, interval) = plan(P {
            recent_429: true,
            prev_interval_s: Some(POST_429_MIN_INTERVAL_S),
            prev_usage: Some(usage(10.0)),
            ..P::default()
        });
        assert!(approx(
            interval,
            POST_429_MIN_INTERVAL_S * POST_429_BACKOFF_MULT
        ));
    }

    #[test]
    fn recent_429_ceiling_exceeds_normal_candidate_max() {
        const { assert!(POST_429_MAX_INTERVAL_S > CANDIDATE_MAX_INTERVAL_S) };
        let (_, interval) = plan(P {
            recent_429: true,
            prev_interval_s: Some(POST_429_MAX_INTERVAL_S),
            prev_usage: Some(usage(10.0)),
            ..P::default()
        });
        assert_eq!(interval, POST_429_MAX_INTERVAL_S);
    }

    #[test]
    fn no_429_uses_normal_ceiling() {
        let (_, interval) = plan(P {
            prev_interval_s: Some(590.0),
            prev_usage: Some(usage(10.0)),
            ..P::default()
        });
        assert_eq!(interval, CANDIDATE_MAX_INTERVAL_S);
    }

    /// The interval under a sustained contended token: each successful poll
    /// re-plans with the same `recent_429` and unmoved usage (the worst case
    /// for convergence).
    fn trajectory(recent_429: bool) -> Vec<f64> {
        let mut prev = None;
        let mut out = Vec::new();
        for _ in 0..12 {
            let (_, interval) = plan(P {
                recent_429,
                prev_interval_s: prev,
                prev_usage: Some(usage(10.0)),
                new_usage: Some(usage(10.0)),
                ..P::default()
            });
            out.push(interval);
            prev = Some(interval);
        }
        out
    }

    #[test]
    fn sustained_429_grows_the_interval_to_the_wide_ceiling() {
        let traj = trajectory(true);
        assert_eq!(*traj.last().unwrap(), POST_429_MAX_INTERVAL_S);
        assert!(traj.windows(2).all(|w| w[0] <= w[1]));
        for w in traj.windows(2) {
            if w[1] < POST_429_MAX_INTERVAL_S {
                assert!(approx(w[1], w[0] * POST_429_BACKOFF_MULT));
            }
        }
    }

    #[test]
    fn without_recency_the_interval_is_capped_at_the_narrow_ceiling() {
        let traj = trajectory(false);
        assert_eq!(
            traj.iter().cloned().fold(0.0, f64::max),
            CANDIDATE_MAX_INTERVAL_S
        );
    }

    // Reset capping.

    fn iso_z(ts: f64) -> String {
        oauth::iso_from_ts(ts).unwrap().replace("+00:00", "Z")
    }

    #[test]
    fn poll_never_scheduled_past_a_future_reset() {
        let reset = NOW + 90.0;
        let (next, interval) = plan(P {
            new_usage: Some(usage_reset(40.0, &iso_z(reset))),
            ..P::default()
        });
        assert!(approx(next, reset + RESET_SLACK_S));
        assert_eq!(interval, CANDIDATE_DEFAULT_INTERVAL_S);
    }

    #[test]
    fn at_limit_keeps_bounded_polling_before_distant_reset() {
        let reset = NOW + 7_200.0;
        for active in [false, true] {
            let (next, interval) = plan(P {
                new_usage: Some(usage_reset(100.0, &iso_z(reset))),
                is_active: active,
                ..P::default()
            });
            assert_eq!(interval, EXHAUSTED_INTERVAL_S);
            assert!(approx(next, NOW + interval));
            assert!(next < reset);
        }
    }

    #[test]
    fn at_limit_poll_is_pulled_to_an_imminent_reset() {
        let reset = NOW + 90.0;
        let (next, interval) = plan(P {
            new_usage: Some(usage_reset(100.0, &iso_z(reset))),
            ..P::default()
        });
        assert_eq!(interval, EXHAUSTED_INTERVAL_S);
        assert!(approx(next, reset + RESET_SLACK_S));
    }

    #[test]
    fn at_limit_ignores_non_future_reset() {
        for reset in [NOW - 90.0, NOW] {
            let (next, interval) = plan(P {
                new_usage: Some(usage_reset(100.0, &iso_z(reset))),
                ..P::default()
            });
            assert_eq!(interval, EXHAUSTED_INTERVAL_S);
            assert!(approx(next, NOW + interval));
        }
    }

    #[test]
    fn jitter_bounds() {
        let early = plan(P {
            rng: 0.0,
            ..P::default()
        })
        .0;
        let late = plan(P {
            rng: 1.0,
            ..P::default()
        })
        .0;
        assert!(approx(early, NOW + CANDIDATE_DEFAULT_INTERVAL_S * 0.9));
        assert!(approx(late, NOW + CANDIDATE_DEFAULT_INTERVAL_S * 1.1));
        for _ in 0..100 {
            let r = random_unit();
            assert!((0.0..1.0).contains(&r));
        }
    }

    // Budget invariants: relationships the measured rate limit demands of the
    // constants (a rolling ~60-minute window of ~28-30 requests).

    #[test]
    fn budget_invariants() {
        const {
            // 3600/180 = 20 requests/hour vs the measured ~28-30/hour window.
            assert!(MIN_INTERVAL_S >= 180.0);
            assert!(SERVE_TTL_S >= 180.0);
            // While saturated, capacity returns at up to ~30/hour; probing at
            // ≥300 s (≤12/hour) lets recovery win.
            assert!(EDGE_BACKOFF_S >= 300.0);
            // A 429 means the trailing hour is full.
            assert!(RECENT_429_WINDOW_S >= 3600.0);
            assert!(POST_429_MIN_INTERVAL_S >= MIN_INTERVAL_S);
            // An urgent episode crosses the band in margin/delta polls.
            assert!(ESCALATION_MARGIN_PCT / MOVEMENT_DELTA_PCT < 27.0);
        }
    }

    // Per-window urgency.

    fn active(prev: Value, new: Value, f: impl FnOnce(P) -> P) -> f64 {
        plan(f(P {
            prev_interval_s: Some(MIN_INTERVAL_S),
            prev_usage: Some(prev),
            new_usage: Some(new),
            is_active: true,
            threshold: 90.0,
            ..P::default()
        }))
        .1
    }

    fn lines_85_97(p: P) -> P {
        P {
            threshold: 85.0,
            weekly_threshold: Some(97.0),
            ..p
        }
    }

    #[test]
    fn the_existing_urgent_plan_is_unchanged_with_weekly_unset() {
        assert_eq!(active(usage(78.0), usage(82.0), |p| p), URGENT_INTERVAL_S);
    }

    #[test]
    fn a_non_max_window_rising_in_its_band_goes_urgent() {
        assert_eq!(
            active(usage7(76.0, 85.0), usage7(78.0, 85.2), |p| p),
            URGENT_INTERVAL_S
        );
    }

    #[test]
    fn the_5h_rising_under_a_flat_weekly_binding() {
        assert_eq!(
            active(usage7(80.0, 94.0), usage7(84.0, 94.0), lines_85_97),
            URGENT_INTERVAL_S
        );
        let (_, interval) = plan(lines_85_97(P {
            prev_interval_s: Some(300.0),
            prev_usage: Some(usage7(80.0, 94.0)),
            new_usage: Some(usage7(84.0, 94.0)),
            ..P::default()
        }));
        assert_eq!(interval, 450.0);
    }

    #[test]
    fn the_weekly_window_burning_toward_its_own_line() {
        assert_eq!(
            active(usage7(20.0, 90.5), usage7(20.0, 96.9), lines_85_97),
            URGENT_INTERVAL_S
        );
        let (_, halved) = plan(lines_85_97(P {
            prev_interval_s: Some(600.0),
            prev_usage: Some(usage7(20.0, 90.5)),
            new_usage: Some(usage7(20.0, 96.9)),
            ..P::default()
        }));
        assert_eq!(halved, 300.0);
    }

    #[test]
    fn a_rise_outside_its_own_band_is_not_urgent() {
        assert_eq!(
            active(usage7(60.0, 94.0), usage7(62.0, 94.0), lines_85_97),
            270.0
        );
    }

    #[test]
    fn a_window_dropping_into_the_band_is_not_urgent() {
        assert_eq!(active(usage(90.0), usage(80.0), |p| p), MIN_INTERVAL_S);
        assert_eq!(
            active(usage7(90.0, 80.0), usage7(60.0, 80.0), |p| p),
            MIN_INTERVAL_S
        );
    }

    #[test]
    fn a_binding_flip_is_not_movement() {
        assert_eq!(
            active(usage7(84.0, 95.9), usage7(84.1, 95.9), lines_85_97),
            270.0
        );
    }

    #[test]
    fn a_window_present_on_one_side_only_is_ignored() {
        assert_eq!(
            active(
                json!({"five_hour": {"pct": 10.0}}),
                usage7(10.0, 85.0),
                |p| p
            ),
            MIN_INTERVAL_S
        );
    }

    #[test]
    fn a_scoped_window_rises_against_the_weekly_line() {
        let u = |fable: f64| {
            json!({
                "five_hour": {"pct": 10.0},
                "seven_day": {"pct": 10.0},
                "scoped": [{"name": "Fable", "pct": fable}],
            })
        };
        let with_fable = |p: P| P {
            models: vec!["Fable"],
            ..lines_85_97(p)
        };
        assert_eq!(active(u(80.0), u(83.0), with_fable), URGENT_INTERVAL_S);
        assert_eq!(active(u(80.0), u(83.0), lines_85_97), 270.0);
    }

    // Scoped probe pause.

    const PNOW: f64 = 1_800_000_000.0;

    fn iso(ts: f64) -> String {
        oauth::iso_from_ts(ts).unwrap()
    }

    #[test]
    fn waits_for_the_buckets_reset() {
        let reset = PNOW + 2.0 * 86400.0;
        assert_eq!(scoped_probe_after(PNOW, Some(&iso(reset)), None), reset);
    }

    #[test]
    fn a_retry_after_is_the_servers_own_deadline() {
        let reset = iso(PNOW + 2.0 * 86400.0);
        assert_eq!(
            scoped_probe_after(PNOW, Some(&reset), Some(600.0)),
            PNOW + 600.0
        );
    }

    #[test]
    fn never_past_the_buckets_reset() {
        let reset = PNOW + 300.0;
        assert_eq!(
            scoped_probe_after(PNOW, Some(&iso(reset)), Some(600.0)),
            reset
        );
    }

    #[test]
    fn no_deadline_named_falls_back_to_a_bounded_wait() {
        for retry in [None, Some(0.0), Some(-5.0)] {
            assert_eq!(
                scoped_probe_after(PNOW, None, retry),
                PNOW + SCOPED_PROBE_RETRY_S
            );
        }
    }

    #[test]
    fn no_deadline_is_further_than_a_weekly_period() {
        let cap = PNOW + SCOPED_PROBE_MAX_PAUSE_S;
        assert_eq!(
            scoped_probe_after(PNOW, Some(&iso(PNOW + 400.0 * 86400.0)), None),
            cap
        );
        assert_eq!(scoped_probe_after(PNOW, None, Some(1e9)), cap);
    }

    fn row(probe_after: Option<f64>, resets_at: Option<f64>) -> Map<String, Value> {
        let mut r = json!({"name": "Fable", "pct": 100.0});
        if let Some(p) = probe_after {
            r["probe_after"] = iso(p).into();
        }
        if let Some(t) = resets_at {
            r["resets_at"] = iso(t).into();
        }
        r.as_object().unwrap().clone()
    }

    #[test]
    fn paused_until_the_deadline() {
        let r = row(Some(PNOW + 600.0), Some(PNOW + 86400.0));
        assert!(scoped_probe_paused(&r, PNOW));
        assert!(scoped_probe_paused(&r, PNOW + 599.0));
        assert!(!scoped_probe_paused(&r, PNOW + 600.0));
    }

    #[test]
    fn a_row_without_a_reset_is_paused_on_its_deadline_alone() {
        assert!(scoped_probe_paused(&row(Some(PNOW + 600.0), None), PNOW));
    }

    #[test]
    fn a_row_with_room_is_never_paused() {
        assert!(!scoped_probe_paused(&row(None, Some(PNOW + 86400.0)), PNOW));
    }

    #[test]
    fn not_paused_past_the_rows_own_reset() {
        let r = row(Some(PNOW + 3600.0), Some(PNOW + 60.0));
        assert!(!scoped_probe_paused(&r, PNOW + 61.0));
    }

    #[test]
    fn a_deadline_this_module_would_not_write_pauses_nothing() {
        assert!(!scoped_probe_paused(
            &row(Some(PNOW + SCOPED_PROBE_MAX_PAUSE_S + 1.0), None),
            PNOW
        ));
        let r = json!({"name": "Fable", "pct": 100.0, "probe_after": 5});
        assert!(!scoped_probe_paused(r.as_object().unwrap(), PNOW));
    }

    #[test]
    fn rejection_reset_drives_the_limiting_reset() {
        let resets_at = "2030-01-01T00:00:00+00:00";
        let u = json!({
            "five_hour": {"pct": 5.0},
            "rejected": {"retry_after_s": 60.0, "resets_at": resets_at},
            "source": oauth::USAGE_SOURCE_HEADERS,
        });
        assert_eq!(
            limiting_reset_ts(Some(&u), NO_MODELS),
            parse_reset_ts(Some(resets_at))
        );
        assert_eq!(parse_reset_ts(Some(resets_at)), Some(1_893_456_000.0));
        assert_eq!(
            parse_reset_ts(Some("2030-01-01T00:00:00Z")),
            Some(1_893_456_000.0)
        );
        assert_eq!(parse_reset_ts(Some("soon")), None);
        assert_eq!(parse_reset_ts(None), None);
    }
}
