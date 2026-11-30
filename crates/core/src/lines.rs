//! Switch lines per usage window. Ports `lines.py`.
//!
//! One `autoswitch.threshold` compared against the binding window (the max of
//! the 5h/7d/per-model percentages) cannot express the policy most people
//! want: ~85-90 on the 5-hour window, which recycles in hours, and 97-99 on
//! the weekly ones, which are the budget. So each window gets its own line
//! (`autoswitch.weeklyThreshold` for the windows that reset weekly) and the
//! engine judges every window against its own.
//!
//! Three quantities per account, in the engine's vocabulary:
//!
//! * RAW headroom ([`oauth::account_headroom`](crate::oauth::account_headroom),
//!   `100 - max pct`) — physical: can the account serve requests, is it
//!   exhausted. Untouched by lines.
//! * [`line_headroom`] per window — policy distance on the 5h scale. A window
//!   at its line scores `100 - threshold` whatever its line, an exhausted one
//!   0, and each side of the line is linear in between (three anchors: 0% ->
//!   100, line -> 100 - threshold, 100% -> 0). With equal lines it is
//!   `100 - pct` bit for bit, so every margin the engine measures in points
//!   keeps its meaning.
//! * the BINDING window — the window with the least line headroom, over-line
//!   windows first. Its `line_headroom` is the account's policy headroom and
//!   its `over` the account's verdict. With equal lines it is the max-pct
//!   window.
//!
//! And one margin: [`line_room`], the points left before the nearest line,
//! each window counted in its own points, for asking whether a landing has
//! room to spare (`autoswitch.hysteresis_pct`) before it re-triggers.
//!
//! Pure functions over the windows
//! [`oauth::relevant_windows`](crate::oauth::relevant_windows) yields: no
//! settings reads, no I/O, and no restated percentages — the raw numbers flow
//! to logs and screens untouched, and the lines are applied only where the
//! engine compares.

use crate::oauth::{FIVE_HOUR_LABEL, Window};

/// The switch line for one window: `weekly_threshold` for every window that
/// resets weekly (7d and per-model), `threshold` for the 5h window and for
/// all of them while no weekly line is configured.
pub fn window_line(label: &str, threshold: f64, weekly_threshold: Option<f64>) -> f64 {
    match weekly_threshold {
        Some(weekly) if label != FIVE_HOUR_LABEL => weekly,
        _ => threshold,
    }
}

/// Policy headroom of one window on the 5h scale (see the module docs).
///
/// The arrangement is load-bearing for exactness at the anchors the engine
/// compares at: `line - pct` is exactly 0.0 at the line, so a window AT its
/// line scores exactly `100 - threshold` and a candidate sitting exactly
/// `hysteresis_pct` better is not refused over a 1e-14 residue (measured:
/// `(line - pct) * (threshold / line)` left one for 15 of the integer line
/// pairs); `100 - pct` is exactly 0.0 at 100%. Equal lines short-circuit to
/// `100 - pct` so the default configuration is bit-identical to raw headroom.
pub fn line_headroom(pct: f64, line: f64, threshold: f64) -> f64 {
    if line == threshold {
        return 100.0 - pct;
    }
    if pct <= line {
        return (100.0 - threshold) + threshold * (line - pct) / line;
    }
    (100.0 - threshold) * (100.0 - pct) / (100.0 - line)
}

/// Points left before the nearest switch line, each window counted in its
/// own points: the least `line - pct` over the windows, negative once one is
/// over. `None` when the account reports no window.
///
/// Not `line_headroom - (100 - threshold)`: that is the room on the 5h
/// scale, `threshold / line` times the real points on any line but the global
/// one, so 10 points under a 98 weekly line (global 90) read 9.2, and 8
/// points under an account's own 60 line read 12. Nor the binding window's
/// alone: it is chosen on that scale, so the window nearest its line in its
/// own points can be another one.
pub fn line_room(windows: &[Window], threshold: f64, weekly_threshold: Option<f64>) -> Option<f64> {
    windows
        .iter()
        .map(|w| window_line(&w.label, threshold, weekly_threshold) - w.pct)
        .reduce(f64::min)
}

/// The window holding an account back, with the numbers the engine compares:
/// its raw `pct` and its own `line` (so a message can quote the comparison
/// actually made — "7d 93% < 97%"), `resets_at` (recovery scheduling) and
/// `line_headroom` (the account's policy headroom).
#[derive(Debug, Clone, PartialEq)]
pub struct BindingWindow {
    pub label: String,
    pub pct: f64,
    pub line: f64,
    pub resets_at: Option<String>,
    pub line_headroom: f64,
}

impl BindingWindow {
    /// At or over its own line — compared directly on the raw pct, never
    /// through a rescaled value or a quotient against 1.0, so the verdict
    /// cannot drift by a rounding ulp at the line.
    pub fn over(&self) -> bool {
        self.pct >= self.line
    }
}

/// The window with the least policy headroom, over-line windows first; ties
/// keep the first in `relevant_windows` order (5h, 7d, then scoped). `None`
/// when the account reports no window.
///
/// Over-line first makes `binding.over() == any(window at/over its line)`
/// hold by construction, so the trigger, the landing gate and the all-above
/// census — which all read the binding window — can never disagree with a
/// per-window check. The ordering is the SAME one the engine ranks and
/// applies hysteresis on: choosing the window by one score and ranking by
/// another made 0.1 more usage look healthier whenever the choice flipped.
///
/// `scale` is the threshold the headroom is measured on, `threshold` in
/// [`line_headroom`]; `None` means `threshold`. An account on a line of its
/// own passes that line as `threshold` and the global threshold as `scale`,
/// so accounts on different lines are scored on one ruler and their headroom
/// compares directly. Each window's line and `over` do not depend on it. In
/// exact arithmetic neither does the window chosen, but at a floating-point
/// tie the rounding does, so every caller that selects a window for one
/// account must pass the same `scale`.
pub fn binding_window(
    windows: &[Window],
    threshold: f64,
    weekly_threshold: Option<f64>,
    scale: Option<f64>,
) -> Option<BindingWindow> {
    let ruler = scale.unwrap_or(threshold);
    let mut best: Option<(bool, BindingWindow)> = None;
    for w in windows {
        let line = window_line(&w.label, threshold, weekly_threshold);
        let candidate = BindingWindow {
            label: w.label.clone(),
            pct: w.pct,
            line,
            resets_at: w.resets_at.clone(),
            line_headroom: line_headroom(w.pct, line, ruler),
        };
        let not_over = !candidate.over();
        let better = match &best {
            None => true,
            Some((best_not_over, b)) => {
                (not_over, candidate.line_headroom) < (*best_not_over, b.line_headroom)
            }
        };
        if better {
            best = Some((not_over, candidate));
        }
    }
    best.map(|(_, b)| b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oauth::{account_headroom, relevant_windows};
    use serde_json::{Value, json};

    const NO_MODELS: &[&str] = &[];

    /// A small deterministic generator (the Python tests use `random.Random`).
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }
        fn uniform(&mut self, a: f64, b: f64) -> f64 {
            a + (b - a) * self.next()
        }
        fn choice<T: Copy>(&mut self, xs: &[T]) -> T {
            xs[((self.next() * xs.len() as f64) as usize).min(xs.len() - 1)]
        }
    }

    fn round1(x: f64) -> f64 {
        (x * 10.0).round() / 10.0
    }

    fn usage7(pct5: f64, pct7: f64) -> Value {
        json!({"five_hour": {"pct": pct5}, "seven_day": {"pct": pct7}})
    }

    fn windows7(pct5: f64, pct7: f64) -> Vec<Window> {
        relevant_windows(Some(&usage7(pct5, pct7)), NO_MODELS)
    }

    fn binding(pct5: f64, pct7: f64, threshold: f64, weekly: Option<f64>) -> BindingWindow {
        binding_window(&windows7(pct5, pct7), threshold, weekly, None).unwrap()
    }

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-6 * b.abs().max(1.0)
    }

    #[test]
    fn window_line_5h_always_takes_the_threshold() {
        assert_eq!(window_line("5h", 85.0, Some(97.0)), 85.0);
    }

    #[test]
    fn window_line_7d_and_scoped_take_the_weekly_line_when_set() {
        assert_eq!(window_line("7d", 85.0, Some(97.0)), 97.0);
        assert_eq!(window_line("Fable", 85.0, Some(97.0)), 97.0);
    }

    #[test]
    fn window_line_unset_weekly_falls_back_everywhere() {
        for label in ["5h", "7d", "Fable"] {
            assert_eq!(window_line(label, 85.0, None), 85.0);
        }
    }

    fn grid() -> Vec<(f64, f64)> {
        let mut g = Vec::new();
        for t in 50..100 {
            for w in 50..100 {
                if t != w {
                    g.push((f64::from(t), f64::from(w)));
                }
            }
        }
        g
    }

    #[test]
    fn equal_lines_are_raw_headroom_bit_for_bit() {
        for p in 0..=1000 {
            let pct = f64::from(p) / 10.0;
            for threshold in [50.0, 85.0, 90.0, 97.5, 99.9] {
                assert_eq!(line_headroom(pct, threshold, threshold), 100.0 - pct);
            }
        }
    }

    #[test]
    fn anchors_are_exact_on_the_integer_grid() {
        for (threshold, line) in grid() {
            assert_eq!(line_headroom(0.0, line, threshold), 100.0);
            assert_eq!(line_headroom(line, line, threshold), 100.0 - threshold);
            assert_eq!(line_headroom(100.0, line, threshold), 0.0);
        }
    }

    #[test]
    fn line_and_exhaustion_anchors_are_exact_for_decimal_settings() {
        for t in (500..1000).step_by(7) {
            for w in (500..1000).step_by(11) {
                if t == w {
                    continue;
                }
                let (threshold, line) = (f64::from(t) / 10.0, f64::from(w) / 10.0);
                assert_eq!(line_headroom(line, line, threshold), 100.0 - threshold);
                assert_eq!(line_headroom(100.0, line, threshold), 0.0);
                assert!(approx(line_headroom(0.0, line, threshold), 100.0));
            }
        }
    }

    #[test]
    fn values_under_and_over_the_weekly_line() {
        assert!(approx(
            line_headroom(93.0, 97.0, 85.0),
            15.0 + 85.0 * 4.0 / 97.0
        ));
        assert_eq!(line_headroom(98.0, 97.0, 85.0), 10.0);
        assert_eq!(line_headroom(99.0, 97.0, 85.0), 5.0);
    }

    #[test]
    fn a_weekly_line_below_the_5h_line() {
        assert!(approx(
            line_headroom(70.0, 80.0, 90.0),
            10.0 + 90.0 * 10.0 / 80.0
        ));
        assert_eq!(line_headroom(85.0, 80.0, 90.0), 7.5);
        assert_eq!(line_headroom(100.0, 80.0, 90.0), 0.0);
    }

    #[test]
    fn the_exact_boundary_that_a_rescale_missed() {
        assert_eq!(line_headroom(86.0, 86.0, 92.0), 8.0);
        assert_eq!(line_headroom(82.0, 92.0, 92.0), 18.0);
    }

    #[test]
    fn monotone_in_each_windows_pct() {
        let mut rng = Rng(7);
        for _ in 0..20000 {
            let threshold = rng.choice(&[50.0, 85.0, 90.0, 97.5]);
            let weekly = Some(rng.choice(&[50.0, 80.0, 97.0, 99.9]));
            let (pct5, pct7) = (rng.uniform(0.0, 100.0), rng.uniform(0.0, 100.0));
            let step = rng.uniform(0.0, 5.0);
            let before = binding(pct5, pct7, threshold, weekly).line_headroom;
            let up5 = binding((pct5 + step).min(100.0), pct7, threshold, weekly).line_headroom;
            let up7 = binding(pct5, (pct7 + step).min(100.0), threshold, weekly).line_headroom;
            assert!(up5 <= before + 1e-12 && up7 <= before + 1e-12);
        }
    }

    #[test]
    fn least_policy_headroom_binds_not_the_highest_pct() {
        let b = binding(5.0, 93.0, 85.0, Some(97.0));
        assert_eq!(
            (b.label.as_str(), b.pct, b.line, b.over()),
            ("7d", 93.0, 97.0, false)
        );
        let b = binding(95.0, 47.0, 85.0, Some(97.0));
        assert_eq!((b.label.as_str(), b.over()), ("5h", true));
    }

    #[test]
    fn over_is_the_direct_comparison_at_the_line() {
        assert!(binding(5.0, 97.0, 85.0, Some(97.0)).over());
        assert!(!binding(5.0, 96.9, 85.0, Some(97.0)).over());
        assert!(binding(85.0, 5.0, 85.0, Some(97.0)).over());
    }

    #[test]
    fn ties_keep_the_first_window() {
        assert_eq!(binding(0.0, 0.0, 90.0, None).label, "5h");
        assert_eq!(binding(50.0, 50.0, 90.0, Some(90.0)).label, "5h");
    }

    #[test]
    fn no_windows_gives_none() {
        assert_eq!(binding_window(&[], 85.0, Some(97.0), None), None);
        assert_eq!(
            binding_window(&relevant_windows(None, NO_MODELS), 85.0, None, None),
            None
        );
    }

    #[test]
    fn resets_at_travels_with_the_window() {
        let usage = json!({
            "five_hour": {"pct": 90.0, "resets_at": "2026-01-01T01:00:00Z"},
            "seven_day": {"pct": 93.0, "resets_at": "2026-01-05T00:00:00Z"},
        });
        let b = binding_window(
            &relevant_windows(Some(&usage), NO_MODELS),
            85.0,
            Some(97.0),
            None,
        )
        .unwrap();
        assert_eq!(
            (b.label.as_str(), b.resets_at.as_deref()),
            ("5h", Some("2026-01-01T01:00:00Z"))
        );
    }

    #[test]
    fn scoped_windows_take_the_weekly_line() {
        let usage = json!({
            "five_hour": {"pct": 5.0},
            "seven_day": {"pct": 10.0},
            "scoped": [{"name": "Fable", "pct": 96.0}],
        });
        let b = binding_window(
            &relevant_windows(Some(&usage), &["Fable"]),
            85.0,
            Some(97.0),
            None,
        )
        .unwrap();
        assert_eq!((b.label.as_str(), b.line, b.over()), ("Fable", 97.0, false));
        let ignored = binding_window(
            &relevant_windows(Some(&usage), NO_MODELS),
            85.0,
            Some(97.0),
            None,
        )
        .unwrap();
        assert_eq!(ignored.label, "7d");
    }

    #[test]
    fn weekly_unset_reproduces_the_max_pct_rule_exactly() {
        let mut rng = Rng(1);
        for _ in 0..20000 {
            let threshold = rng.choice(&[50.0, 85.0, 90.0, 97.5, 99.9]);
            let pct5 = round1(rng.uniform(0.0, 100.0));
            let pct7 = round1(rng.uniform(0.0, 100.0));
            let b = binding(pct5, pct7, threshold, None);
            assert_eq!(b.pct, pct5.max(pct7));
            assert_eq!(b.label, if pct5 >= pct7 { "5h" } else { "7d" });
            assert_eq!(
                Some(b.line_headroom),
                account_headroom(Some(&usage7(pct5, pct7)), NO_MODELS)
            );
            assert_eq!(b.over(), pct5.max(pct7) >= threshold);
        }
    }

    #[test]
    fn over_matches_any_window_and_headroom_matches_the_minimum() {
        let mut rng = Rng(2);
        for _ in 0..20000 {
            let threshold = rng.choice(&[50.0, 85.0, 90.0, 97.5]);
            let weekly = rng.choice(&[None, Some(80.0), Some(97.0), Some(99.9)]);
            let pct5 = round1(rng.uniform(0.0, 100.0));
            let pct7 = round1(rng.uniform(0.0, 100.0));
            let b = binding(pct5, pct7, threshold, weekly);
            let line7 = window_line("7d", threshold, weekly);
            assert_eq!(b.over(), pct5 >= threshold || pct7 >= line7);
            assert_eq!(
                b.line_headroom,
                line_headroom(pct5, threshold, threshold)
                    .min(line_headroom(pct7, line7, threshold))
            );
        }
    }

    #[test]
    fn the_binding_flip_is_continuous() {
        assert_eq!(binding(86.7, 99.0, 85.0, Some(97.0)).line_headroom, 5.0);
        assert_eq!(binding(86.8, 99.0, 85.0, Some(97.0)).line_headroom, 5.0);
    }

    fn one_window() -> Vec<Window> {
        vec![Window::new("5h", 50.0, Some("2024-01-05T00:00:00Z"))]
    }

    #[test]
    fn a_scale_scores_the_room_on_that_ruler() {
        let b = binding_window(&one_window(), 60.0, None, Some(90.0)).unwrap();
        assert_eq!(b.line_headroom, 25.0);
        assert_eq!(b.line_headroom, line_headroom(50.0, 60.0, 90.0));
    }

    #[test]
    fn no_scale_is_the_line_as_its_own_ruler() {
        assert_eq!(
            binding_window(&one_window(), 60.0, None, None)
                .unwrap()
                .line_headroom,
            50.0
        );
        assert_eq!(
            binding_window(&one_window(), 60.0, None, Some(60.0))
                .unwrap()
                .line_headroom,
            50.0
        );
    }

    #[test]
    fn scale_moves_only_the_room() {
        let plain = binding_window(&one_window(), 60.0, None, None).unwrap();
        for scale in [50.0, 85.0, 90.0, 95.0] {
            let b = binding_window(&one_window(), 60.0, None, Some(scale)).unwrap();
            assert_eq!(
                (&b.label, b.pct, b.line, &b.resets_at, b.over()),
                (
                    &plain.label,
                    plain.pct,
                    plain.line,
                    &plain.resets_at,
                    plain.over()
                )
            );
        }
    }

    #[test]
    fn the_scale_can_change_which_window_binds() {
        // 5h 73.3% on a 55.5 line and 7d 94% on a 90 weekly line tie at 6.0
        // on the 90 scale (first window wins the tie); on the 55.5 ruler the
        // 7d window has 26.7 against the 5h window's 26.700000000000003.
        let w = windows7(73.3, 94.0);
        assert_eq!(
            binding_window(&w, 55.5, Some(90.0), Some(90.0))
                .unwrap()
                .label,
            "5h"
        );
        assert_eq!(
            binding_window(&w, 55.5, Some(90.0), None).unwrap().label,
            "7d"
        );
    }

    #[test]
    fn line_room_each_window_against_its_own_line() {
        assert_eq!(
            line_room(&windows7(80.0, 88.0), 90.0, Some(98.0)),
            Some(10.0)
        );
        assert_eq!(
            line_room(&windows7(50.0, 89.0), 90.0, Some(98.0)),
            Some(9.0)
        );
    }

    #[test]
    fn line_room_is_not_the_5h_scale() {
        let w = windows7(0.0, 88.0);
        let b = binding_window(&w, 90.0, Some(98.0), None).unwrap();
        assert_eq!(((b.line_headroom - 10.0) * 100.0).round() / 100.0, 9.18);
        assert_eq!(line_room(&w, 90.0, Some(98.0)), Some(10.0));
        let w = windows7(0.0, 52.0);
        let b = binding_window(&w, 60.0, None, Some(90.0)).unwrap();
        assert_eq!(b.line_headroom - 10.0, 12.0);
        assert_eq!(line_room(&w, 60.0, None), Some(8.0));
    }

    #[test]
    fn line_room_is_not_only_the_binding_window() {
        let w = windows7(81.0, 88.5);
        assert_eq!(
            binding_window(&w, 90.0, Some(98.0), None).unwrap().label,
            "7d"
        );
        assert_eq!(line_room(&w, 90.0, Some(98.0)), Some(9.0));
    }

    #[test]
    fn line_room_negative_once_over() {
        assert_eq!(
            line_room(&windows7(92.0, 10.0), 90.0, Some(98.0)),
            Some(-2.0)
        );
    }

    #[test]
    fn line_room_no_window_is_none() {
        assert_eq!(line_room(&[], 90.0, Some(98.0)), None);
    }
}
