//! Weekly usage pace. Ports `pace.py` (issue #125).
//!
//! A weekly window is "ahead of pace" when the account has used more of it than
//! the fraction of the weekly reset cycle that has elapsed so far, e.g. 40% used
//! at the 20%-through-the-week mark. Applies only to weekly windows (`seven_day`
//! and every `scoped` per-model window); the 5h window is excluded because it
//! resets too fast for pace to mean anything (it starts "ahead of pace" almost by
//! definition early in the window, and the store's poll floor of ~3 minutes,
//! drifting to ~10 minutes when idle, is a large fraction of a 5h window but
//! negligible against a week).
//!
//! [`compute_pace`] is pure: it consumes an already-fetched window and the
//! snapshot's `fetched_at`, never fetches anything, and has no influence on poll
//! cadence (that stays in `poll_policy`). Elapsed time is measured against
//! `fetched_at` rather than the wall clock, so a snapshot served stale
//! (last-good data re-served after a failed refetch) is evaluated against the
//! clock it was actually measured at.

use chrono::{DateTime, NaiveDateTime};
use serde_json::Value;

/// Weekly windows reset on a fixed 7-day cadence.
pub const WEEKLY_PERIOD_S: f64 = 7.0 * 86400.0;

/// Suppress the marker for this long after a weekly reset. Right after reset,
/// elapsed is tiny so `expected_pct` is near zero and almost any usage reads as
/// "far ahead": a false positive, not a genuine pace warning. A plain
/// `elapsed == 0` guard is not enough, since a snapshot fetched shortly after
/// reset already has a nonzero (if small) elapsed time.
pub const SUPPRESS_AFTER_RESET_S: f64 = 24.0 * 3600.0;

/// Minimum (actual - expected) percentage-point gap before showing a marker.
/// Below this, "ahead of pace" is within normal usage variance and would only
/// add noise to dense usage rows. A flat gap also means the marker cannot fire
/// once expected passes (100 - threshold), the last ~day of the week, since pct
/// tops out at 100. Deliberate: by then the percentage itself tells the story,
/// and a maxed window is the switcher's job anyway.
pub const AHEAD_THRESHOLD_PCT: f64 = 15.0;

/// One weekly window's pace at the moment its snapshot was fetched.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaceResult {
    /// % of the week's budget "on schedule" usage would be at.
    pub expected_pct: f64,
    /// The window's actual pct.
    pub actual_pct: f64,
    /// Time since this window's current cycle started.
    pub elapsed_s: f64,
    /// The window's full cycle length (e.g. 7 days).
    pub period_s: f64,
    /// `actual_pct - expected_pct >= ` the "meaningfully ahead" threshold.
    pub ahead: bool,
}

/// Tunables of [`compute_pace_with`]; [`Default`] gives the module constants.
#[derive(Debug, Clone, Copy)]
pub struct PaceParams {
    pub period_s: f64,
    pub suppress_after_reset_s: f64,
    pub ahead_threshold_pct: f64,
}

impl Default for PaceParams {
    fn default() -> Self {
        PaceParams {
            period_s: WEEKLY_PERIOD_S,
            suppress_after_reset_s: SUPPRESS_AFTER_RESET_S,
            ahead_threshold_pct: AHEAD_THRESHOLD_PCT,
        }
    }
}

/// POSIX timestamp of an ISO 8601 `resets_at`, or `None` when missing or
/// unparseable. Accepts what `datetime.fromisoformat` does for the forms the
/// usage API sends (an offset or `Z`, `T` or space separator). A value with no
/// offset is read as UTC.
pub fn parse_iso_timestamp(text: &str) -> Option<f64> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        return Some(timestamp(dt.timestamp(), dt.timestamp_subsec_nanos()));
    }
    let spaced = text.replacen(' ', "T", 1);
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f%:z", "%Y-%m-%dT%H:%M%:z"] {
        if let Ok(dt) = DateTime::parse_from_str(&spaced, fmt) {
            return Some(timestamp(dt.timestamp(), dt.timestamp_subsec_nanos()));
        }
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(&spaced, fmt) {
            let utc = dt.and_utc();
            return Some(timestamp(utc.timestamp(), utc.timestamp_subsec_nanos()));
        }
    }
    None
}

fn timestamp(secs: i64, nanos: u32) -> f64 {
    secs as f64 + f64::from(nanos) / 1e9
}

/// A window's `pct`: a JSON number (or boolean, which Python counts as an int).
fn pct_of(window: &serde_json::Map<String, Value>) -> Option<f64> {
    match window.get("pct")? {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

/// [`compute_pace_with`] with the module's constants.
pub fn compute_pace(window: Option<&Value>, fetched_at: Option<f64>) -> Option<PaceResult> {
    compute_pace_with(window, fetched_at, PaceParams::default())
}

/// Pace for one weekly usage window, or `None` when pace is not computable or
/// not meaningful.
///
/// `window` is a raw window object (`{"pct": ..., "resets_at": ...}`) as stored
/// in a usage entry's `last_good`. `resets_at` is the *next* reset, not the
/// current window's start, since that is the only timestamp the usage API
/// provides. The start is derived by rolling `resets_at` by whole `period_s`
/// increments until it lands at or before `fetched_at`; this is correct however
/// many cycles old `resets_at` is, including a not-yet-rolled-forward stale value.
///
/// `None` when the window is missing or not an object, `pct`/`resets_at` are
/// not usable, or the elapsed time since the window's start is inside
/// `suppress_after_reset_s`.
pub fn compute_pace_with(
    window: Option<&Value>,
    fetched_at: Option<f64>,
    params: PaceParams,
) -> Option<PaceResult> {
    let window = window?.as_object()?;
    let fetched_at = fetched_at?;
    let pct = pct_of(window)?;
    let next_reset = parse_iso_timestamp(window.get("resets_at")?.as_str()?)?;

    // (next_reset - fetched_at) mod period_s is the time remaining until the
    // next reset, folded into [0, period_s); period_s minus that is the time
    // since the current window started, however many whole cycles next_reset
    // is ahead of or behind fetched_at.
    let period_s = params.period_s;
    let remaining = (next_reset - fetched_at).rem_euclid(period_s);
    let elapsed = if remaining == 0.0 {
        0.0
    } else {
        period_s - remaining
    };

    if elapsed < params.suppress_after_reset_s {
        return None;
    }

    let expected_pct = ((elapsed / period_s) * 100.0).min(100.0);
    Some(PaceResult {
        expected_pct,
        actual_pct: pct,
        elapsed_s: elapsed,
        period_s,
        ahead: (pct - expected_pct) >= params.ahead_threshold_pct,
    })
}

/// Linear-projection ETA (POSIX timestamp) for when usage would hit 100%.
///
/// JSON-only (issue #125): the projection assumes a constant burn rate, which
/// has wide error bars against real, bursty usage, and would look falsely
/// precise in the UI. `None` when there is no measurable rate (no elapsed time,
/// or usage is not climbing).
pub fn projected_exhaustion_ts(pace: &PaceResult, fetched_at: f64) -> Option<f64> {
    if pace.elapsed_s <= 0.0 || pace.actual_pct <= 0.0 {
        return None;
    }
    let rate_pct_per_s = pace.actual_pct / pace.elapsed_s;
    if rate_pct_per_s <= 0.0 {
        return None;
    }
    let remaining_pct = 100.0 - pace.actual_pct;
    if remaining_pct <= 0.0 {
        return Some(fetched_at);
    }
    Some(fetched_at + remaining_pct / rate_pct_per_s)
}

/// Whether, at the current burn rate, usage stays under 100% through reset.
///
/// JSON-only, like [`projected_exhaustion_ts`]: a boolean "should I worry" is
/// safe to expose, but it is still a linear projection with wide error bars
/// against bursty usage, so it stays out of every human-facing surface. `None`
/// when there is no measurable rate to extrapolate from.
///
/// Relationship to the `(ahead)` marker: at a constant rate the projected total
/// is `100 × actual/expected`, so this is false exactly when the window is over
/// expected *at all*: the marker's signal with no threshold. A window can report
/// `willLastToReset: false` with no marker, since the marker also requires being
/// [`AHEAD_THRESHOLD_PCT`] over expected. Deliberate: scripts get the sensitive
/// signal, the UI gets the noise-gated one.
pub fn will_last_to_reset(pace: &PaceResult) -> Option<bool> {
    if pace.actual_pct <= 0.0 {
        return Some(true); // no usage yet: nothing to run out of before reset
    }
    if pace.elapsed_s <= 0.0 {
        return None;
    }
    let rate_pct_per_s = pace.actual_pct / pace.elapsed_s;
    if rate_pct_per_s <= 0.0 {
        return None;
    }
    let projected_total_pct = pace.actual_pct + rate_pct_per_s * (pace.period_s - pace.elapsed_s);
    Some(projected_total_pct <= 100.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use serde_json::json;

    const NOW: f64 = 1_700_000_000.0;
    const DAY: f64 = 86400.0;
    const WEEK: f64 = WEEKLY_PERIOD_S;

    fn iso(ts: f64) -> String {
        let secs = ts.floor();
        let nanos = ((ts - secs) * 1e9).round() as u32;
        Utc.timestamp_opt(secs as i64, nanos).unwrap().to_rfc3339()
    }

    fn window(pct: f64, resets_at: Option<f64>) -> Value {
        let mut w = json!({ "pct": pct });
        if let Some(ts) = resets_at {
            w["resets_at"] = json!(iso(ts));
        }
        w
    }

    fn pace(pct: f64, resets_at: f64) -> Option<PaceResult> {
        compute_pace(Some(&window(pct, Some(resets_at))), Some(NOW))
    }

    #[test]
    fn one_day_into_the_week() {
        let r = pace(20.0, NOW + 6.0 * DAY).unwrap();
        assert_eq!(r.elapsed_s, DAY);
        assert_eq!(r.expected_pct, (DAY / WEEK) * 100.0);
    }

    #[test]
    fn right_at_reset_boundary_is_suppressed() {
        assert!(pace(5.0, NOW + WEEK).is_none());
    }

    #[test]
    fn stale_resets_at_multiple_cycles_in_the_past_still_resolves() {
        let r = pace(20.0, NOW - 2.0 * WEEK - DAY).unwrap();
        assert_eq!(r.elapsed_s, DAY);
    }

    #[test]
    fn missing_fields_return_none() {
        assert!(compute_pace(None, Some(NOW)).is_none());
        assert!(compute_pace(Some(&json!({"pct": 10.0})), Some(NOW)).is_none());
        assert!(compute_pace(Some(&json!({"resets_at": iso(NOW + DAY)})), Some(NOW)).is_none());
        assert!(compute_pace(Some(&window(10.0, Some(NOW + DAY))), None).is_none());
        assert!(
            compute_pace(
                Some(&json!({"pct": 10.0, "resets_at": "not-a-date"})),
                Some(NOW)
            )
            .is_none()
        );
        assert!(compute_pace(Some(&json!([1, 2])), Some(NOW)).is_none());
        assert!(
            compute_pace(
                Some(&json!({"pct": "10", "resets_at": iso(NOW)})),
                Some(NOW)
            )
            .is_none()
        );
    }

    #[test]
    fn suppression_window_edges() {
        let elapsed = SUPPRESS_AFTER_RESET_S - 1.0;
        assert!(pace(50.0, NOW + WEEK - elapsed).is_none());
        let elapsed = SUPPRESS_AFTER_RESET_S;
        let r = pace(50.0, NOW + WEEK - elapsed).unwrap();
        assert_eq!(r.elapsed_s, elapsed);
    }

    #[test]
    fn ahead_threshold() {
        assert!(pace(50.0, NOW + 6.0 * DAY).unwrap().ahead);
        assert!(!pace(20.0, NOW + 6.0 * DAY).unwrap().ahead);
        assert!(!pace(5.0, NOW + 6.0 * DAY).unwrap().ahead);
    }

    #[test]
    fn projected_exhaustion() {
        let r = pace(50.0, NOW + 6.0 * DAY).unwrap();
        assert_eq!(projected_exhaustion_ts(&r, NOW), Some(NOW + DAY));
        let r = pace(120.0, NOW + 6.0 * DAY).unwrap();
        assert_eq!(projected_exhaustion_ts(&r, NOW), Some(NOW));
        let r = pace(0.0, NOW + 6.0 * DAY).unwrap();
        assert_eq!(projected_exhaustion_ts(&r, NOW), None);
    }

    #[test]
    fn will_last() {
        for (pct, expected) in [(10.0, true), (50.0, false), (0.0, true), (12.0, true)] {
            let r = pace(pct, NOW + 6.0 * DAY).unwrap();
            assert_eq!(will_last_to_reset(&r), Some(expected), "pct {pct}");
        }
    }

    #[test]
    fn will_last_flips_exactly_at_expected_pct() {
        for days in [1.0, 2.5, 4.0, 6.0] {
            let resets_at = NOW + (7.0 - days) * DAY;
            let expected = (days * DAY / WEEK) * 100.0;
            let over = pace(expected + 0.5, resets_at).unwrap();
            let under = pace(expected - 0.5, resets_at).unwrap();
            assert_eq!(will_last_to_reset(&over), Some(false));
            assert_eq!(will_last_to_reset(&under), Some(true));
        }
    }

    #[test]
    fn slightly_ahead_reads_wont_last_with_no_marker() {
        let r = pace(25.0, NOW + 6.0 * DAY).unwrap();
        assert!(!r.ahead);
        assert_eq!(will_last_to_reset(&r), Some(false));
    }

    #[test]
    fn parses_the_iso_forms_fromisoformat_reads() {
        let want = Some(NOW);
        assert_eq!(parse_iso_timestamp("2023-11-14T22:13:20+00:00"), want);
        assert_eq!(parse_iso_timestamp("2023-11-14T22:13:20Z"), want);
        assert_eq!(parse_iso_timestamp("2023-11-14 22:13:20+00:00"), want);
        assert_eq!(
            parse_iso_timestamp("2023-11-15T00:13:20.000000+02:00"),
            want
        );
        assert_eq!(parse_iso_timestamp("2023-11-14T22:13:20"), want);
        assert_eq!(parse_iso_timestamp("nope"), None);
    }
}
