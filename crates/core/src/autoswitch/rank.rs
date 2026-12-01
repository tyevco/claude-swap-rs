//! Candidate ranking: the pure snapshot rankings each strategy and trigger
//! uses, and the no-return bar with its release. No emits, no state writes,
//! so a tick can rank twice (the two-phase commit) on different snapshots.

use std::cmp::Ordering;

use serde_json::Value;

use super::{
    AutoSwitchEngine, HORIZON_HEADROOM_RATIO, Headroom, Policies, RECOVERY_HORIZON_S,
    RECOVERY_HYSTERESIS_S, SPENT_HEADROOM_PCT, State, ThresholdMap, Usage, dict,
};
use crate::lines::{BindingWindow, binding_window, line_room};
use crate::models::AccountPolicy;
use crate::oauth;
use crate::poll_policy::parse_reset_ts;
use crate::settings::AutoSwitchSettings;
use crate::usage_store::UsageEntry;
use std::collections::BTreeMap;

/// Does a candidate beat the active by enough to move, every account over
/// its own switch lines?
///
/// The margin is [`HORIZON_HEADROOM_RATIO`] times the active's headroom,
/// capped at [`SPENT_HEADROOM_PCT`] points. Either alone fails a measured
/// case:
///
/// ```text
/// no margin       active 5 pts, peer 6: moves, burns the point back,
///                 and moves again (four switches in 35 minutes)
/// ratio alone     active 10 pts, peer 19: holds a 90% account while an
///                 81% one sits idle
/// ```
///
/// Both sides are RAW headroom (`100 - max pct`), never line headroom: past
/// its lines an account's line headroom is its room rescaled by how much room
/// its line reserved, and a ratio against a line every account has already
/// crossed measures the policy, not the quota.
///
/// The cap leaves the move one-way: the return leg is the no-return bar's
/// call ([`AutoSwitchEngine::no_return_account`]), and burn on the new active
/// opens that bar only once the active is down to a sliver. The bar's release
/// reuses this margin in every regime, so a recovered account that clears it
/// is never still barred.
pub fn all_above_margin_met(candidate_headroom: f64, active_headroom: f64) -> bool {
    let required =
        (active_headroom * HORIZON_HEADROOM_RATIO).min(active_headroom + SPENT_HEADROOM_PCT);
    candidate_headroom >= required
}

/// Epoch of an account's 7-day (weekly) window reset, or `None` if unknown
/// or already past.
///
/// The consume-first strategy ranks by this: the weekly window is the
/// perishable quota (the 5-hour one recycles too fast to plan around). A
/// stale snapshot can carry a `resets_at` that has since elapsed; treated as
/// a real instant it would sort the just-rolled-over account (the least
/// perishable quota of all) as "soonest", so past == unknown. Plain
/// `ts <= now`: `RESET_SLACK_S` is poll-scheduling lag tolerance, not ranking
/// input.
pub fn seven_day_reset_ts(usage: Option<&Value>, now: f64) -> Option<f64> {
    let window = usage?.get("seven_day")?.as_object()?;
    let ts = parse_reset_ts(window.get("resets_at").and_then(Value::as_str))?;
    (ts > now).then_some(ts)
}

/// When this account's *binding* window comes back, as a sort key.
///
/// The binding window is the one holding the account back: the window with
/// the least headroom against its own switch line (`lines::binding_window`),
/// which with one line is simply the highest utilization among the windows
/// that gate it (the set `account_headroom` measures, so ranking and headroom
/// never disagree about which window matters). With a weekly line both lines
/// are required; without one the threshold cannot change the answer.
///
/// Not the weekly window: with every account in the 90s, what decides where
/// to go is which 5-hour window rolls over first, routinely minutes away
/// while the weekly one is days away.
///
/// The binding window is picked first, then its reset read: filtering on the
/// reset before the max lets a lower window win whenever the binding one's
/// reset is unknown (measured: 7d at 95% with no `resets_at` and 5h at 40%
/// resetting in an hour returned "back in an hour").
///
/// `inf` when unknown or already past, so such accounts sort last rather
/// than masquerading as "back immediately".
pub fn binding_recovery_ts(
    usage: Option<&Value>,
    models: &[String],
    now: f64,
    threshold: Option<f64>,
    weekly_threshold: Option<f64>,
    scale: Option<f64>,
) -> f64 {
    let windows = oauth::relevant_windows(usage, models);
    if windows.is_empty() {
        return f64::INFINITY;
    }
    let resets_at = match weekly_threshold {
        None => {
            // `max` keeps the first of equal maxima.
            let mut best = &windows[0];
            for w in &windows[1..] {
                if w.pct > best.pct {
                    best = w;
                }
            }
            best.resets_at.clone()
        }
        Some(weekly) => {
            let threshold = threshold.expect("threshold is required alongside weekly_threshold");
            binding_window(&windows, threshold, Some(weekly), scale).and_then(|b| b.resets_at)
        }
    };
    match parse_reset_ts(resets_at.as_deref()) {
        Some(ts) if ts > now => ts,
        _ => f64::INFINITY,
    }
}

/// Whether every measured candidate is at or over its own switch lines.
///
/// An unmeasured candidate (`None`: no readable window) does not block the
/// verdict (it cannot be chosen either) as long as at least one candidate
/// was measured. Each flag is that account's verdict against ITS OWN lines,
/// so one account with a higher line still under it is a real landing spot.
pub fn every_candidate_above_threshold(
    candidates: &[String],
    over: &BTreeMap<String, Option<bool>>,
) -> bool {
    let measured: Vec<bool> = candidates
        .iter()
        .filter_map(|n| over.get(n).copied().flatten())
        .collect();
    !measured.is_empty() && measured.into_iter().all(|o| o)
}

/// Whether the active account AND every measured candidate are at or over
/// their own switch lines: the state where "land somewhere healthy" has no
/// answer. Requires the active's own verdict: without it we do not know we
/// are in this state, and guessing would relax the landing rule on an
/// ordinary tick.
pub fn every_account_above_threshold(
    candidates: &[String],
    over: &BTreeMap<String, Option<bool>>,
    active_over: Option<bool>,
) -> bool {
    active_over == Some(true) && every_candidate_above_threshold(candidates, over)
}

/// Whether an account's stored reading is a current measurement: taken
/// within the serve TTL, with no failed refresh since. `fresh` alone reads
/// the time of the last success, which a later 429 does not move.
pub fn reading_verified(entry: Option<&UsageEntry>, now: f64) -> bool {
    entry.is_some_and(|e| e.sentinel.is_none() && e.consecutive_failures == 0 && e.fresh(now))
}

/// Total order over sort keys holding `f64`s (no NaN reaches a key).
fn cmp_f(a: f64, b: f64) -> Ordering {
    a.partial_cmp(&b).unwrap_or(Ordering::Equal)
}

/// A sort key: a sequence of numbers compared lexicographically, as Python
/// compares the tuples the ranking builds (`False < True` as `0 < 1`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Key(pub Vec<f64>);

impl Key {
    fn cmp(&self, other: &Key) -> Ordering {
        for (a, b) in self.0.iter().zip(&other.0) {
            match cmp_f(*a, *b) {
                Ordering::Equal => continue,
                o => return o,
            }
        }
        self.0.len().cmp(&other.0.len())
    }
}

fn flag(b: bool) -> f64 {
    if b { 1.0 } else { 0.0 }
}

/// Stable sort by key: list order (sequence order) breaks ties.
fn sorted(mut ranked: Vec<(Key, String)>) -> Vec<String> {
    ranked.sort_by(|a, b| a.0.cmp(&b.0));
    ranked.into_iter().map(|(_, n)| n).collect()
}

/// `_rank_candidates`' inputs.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RankArgs<'a> {
    pub trigger: &'a str,
    pub consume_first: bool,
    pub oauth_candidates: &'a [String],
    pub no_return: Option<&'a str>,
    pub usage: &'a Usage,
    pub headroom: &'a Headroom,
    pub current: &'a str,
    pub active_headroom: Option<f64>,
    pub settings: &'a AutoSwitchSettings,
    pub now: f64,
    /// `None`: the global line for every account.
    pub thresholds: Option<&'a ThresholdMap>,
}

/// `_rank_priority_candidates`' inputs.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PriorityArgs<'a> {
    pub oauth_candidates: &'a [String],
    pub usage: &'a Usage,
    pub headroom: &'a Headroom,
    pub current: &'a str,
    /// Whether the active account may win ties: it is a primary account.
    pub active_enabled: bool,
    pub settings: &'a AutoSwitchSettings,
    pub now: f64,
    pub thresholds: &'a ThresholdMap,
    pub policies: &'a Policies,
}

/// `_rank_verified_landings`' inputs.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LandingArgs<'a> {
    pub oauth_candidates: &'a [String],
    pub entries: &'a BTreeMap<String, UsageEntry>,
    pub usage: &'a Usage,
    pub headroom: &'a Headroom,
    pub settings: &'a AutoSwitchSettings,
    pub now: f64,
    pub thresholds: &'a ThresholdMap,
    pub policies: &'a Policies,
    /// Require `reading_verified` (an `active-stale` landing, and the second
    /// phase of a `fallback-return`).
    pub verified: bool,
    /// Points of room a landing needs under each of its lines: the
    /// hysteresis margin, or `autoswitch.fallbackReturnPct` for a
    /// `fallback-return`.
    pub margin: f64,
}

fn priority_of(policies: &Policies, num: &str) -> i64 {
    policies
        .get(num)
        .map_or(AccountPolicy::default().priority, |p| p.priority)
}

impl AutoSwitchEngine {
    /// The window binding this account under the tick's lines (see
    /// `lines::binding_window`), or `None` when it reports no window. `line`
    /// is the account's effective threshold from the tick's map. Reads only
    /// the engine's models and the `settings` it is handed: a tick snapshots
    /// its settings once.
    pub(crate) fn binding(
        &self,
        value: Option<&Value>,
        settings: &AutoSwitchSettings,
        line: f64,
    ) -> Option<BindingWindow> {
        binding_window(
            &oauth::relevant_windows(value, &self.models),
            line,
            settings.weekly_threshold,
            Some(settings.threshold),
        )
    }

    /// Points left before this account's nearest line under the tick's lines
    /// (see `lines::line_room`), or `None` when it reports no window.
    pub(crate) fn room(
        &self,
        value: Option<&Value>,
        settings: &AutoSwitchSettings,
        line: f64,
    ) -> Option<f64> {
        line_room(
            &oauth::relevant_windows(value, &self.models),
            line,
            settings.weekly_threshold,
        )
    }

    /// Priority rotation never lands at or above any configured line.
    pub(crate) fn priority_ready(
        &self,
        value: Option<&Value>,
        headroom: Option<f64>,
        settings: &AutoSwitchSettings,
        threshold: f64,
    ) -> bool {
        headroom.is_some_and(|h| h > 0.0)
            && self
                .binding(value, settings, threshold)
                .is_some_and(|b| !b.over())
    }

    /// Highest usable tier, then earliest weekly reset, with stable ties.
    ///
    /// Pure snapshot ranking, also used after the pre-switch refresh. Unknown
    /// reset times sort last within a tier; an eligible active account wins
    /// equal keys, so changing usage alone cannot cause ping-pong. Unlike the
    /// other strategies, even at-limit/failover never selects an account at
    /// its switch line. Priorities do not bypass eligibility checks.
    pub(crate) fn rank_priority_candidates(
        &self,
        a: &PriorityArgs<'_>,
    ) -> (Vec<String>, bool, Option<f64>) {
        let key = |num: &str| -> Key {
            let reset = seven_day_reset_ts(dict(a.usage, num), a.now);
            Key(vec![
                -(priority_of(a.policies, num) as f64),
                reset.unwrap_or(f64::INFINITY),
            ])
        };
        let ready = |num: &str| {
            self.priority_ready(
                dict(a.usage, num),
                a.headroom.get(num).copied().flatten(),
                a.settings,
                a.thresholds.get(num),
            )
        };
        let active_key = (a.active_enabled && ready(a.current)).then(|| key(a.current));
        let ranked: Vec<(Key, String)> = a
            .oauth_candidates
            .iter()
            .filter(|num| ready(num))
            .map(|num| (key(num), num.clone()))
            .filter(|(k, _)| {
                active_key
                    .as_ref()
                    .is_none_or(|ak| k.cmp(ak) == Ordering::Less)
            })
            .collect();
        (
            sorted(ranked),
            a.oauth_candidates
                .iter()
                .any(|n| a.headroom.get(n).copied().flatten().is_some()),
            seven_day_reset_ts(dict(a.usage, a.current), a.now),
        )
    }

    /// Where an `active-stale` move may land, best first.
    ///
    /// The move is made because the active account cannot be measured, so
    /// the landing has to be: a reading that is [`reading_verified`], below
    /// every one of its own lines, with the hysteresis margin of room under
    /// each (the room a `consume-first` landing needs, for the same reason:
    /// the cooldown this move starts must not hold the engine on an account
    /// about to cross). The active's stored number is not compared against,
    /// since it is the one figure here that is not a measurement.
    ///
    /// A `fallback-return` lands by the same rule (it leaves an account that
    /// is fine, so the landing must be one that will stay fine), ranking
    /// first on the stored snapshot and then, verified, on a fresh read. Its
    /// margin is `autoswitch.fallbackReturnPct` when set (0 takes any primary
    /// below its lines), else the hysteresis margin.
    ///
    /// Ordered as the strategy orders a forced move: by tier then soonest
    /// weekly reset under `priority-consume-first`, soonest weekly reset
    /// under `consume-first` and `weekly-first`, else most headroom against
    /// the account's own lines.
    pub(crate) fn rank_verified_landings(&self, a: &LandingArgs<'_>) -> Vec<String> {
        let by_reset = matches!(
            a.settings.strategy.as_str(),
            "consume-first" | "weekly-first"
        );
        let by_tier = a.settings.strategy == "priority-consume-first";
        let mut ranked = Vec::new();
        for num in a.oauth_candidates {
            let Some(h) = a.headroom.get(num).copied().flatten() else {
                continue;
            };
            if h <= 0.0 || (a.verified && !reading_verified(a.entries.get(num), a.now)) {
                continue;
            }
            let line = a.thresholds.get(num);
            let value = dict(a.usage, num);
            let room = self
                .room(value, a.settings, line)
                .unwrap_or(line - (100.0 - h));
            if room <= 0.0 || room < a.margin {
                continue;
            }
            let lh = self
                .binding(value, a.settings, line)
                .map_or(h, |b| b.line_headroom);
            let soonest = seven_day_reset_ts(value, a.now).unwrap_or(f64::INFINITY);
            let key = if by_tier {
                Key(vec![-(priority_of(a.policies, num) as f64), soonest])
            } else if by_reset {
                Key(vec![soonest, -lh])
            } else {
                Key(vec![-lh])
            };
            ranked.push((key, num.clone()));
        }
        sorted(ranked)
    }

    /// Filter and rank OAuth candidates for this tick's trigger.
    ///
    /// Returns `(ordered, any_known, active_reset_ts)`. Pure, so the
    /// consume-first two-phase commit can run it twice per tick: on the
    /// stored snapshot to decide provisionally, then on the escalated
    /// refetch to re-verify before switching.
    pub(crate) fn rank_candidates(&self, a: &RankArgs<'_>) -> (Vec<String>, bool, Option<f64>) {
        let global = ThresholdMap::new(Default::default(), a.settings.threshold);
        let thresholds = a.thresholds.unwrap_or(&global);
        let settings = a.settings;
        let trigger = a.trigger;
        let consume_first = a.consume_first;
        // weekly-first is `best` with consume-first's ranking: the same
        // departure line, landing gates, hysteresis and escapes as `best`,
        // but a proactive move picks the eligible account whose weekly
        // window resets soonest, since its unused weekly quota is lost first.
        let weekly_first = settings.strategy == "weekly-first";
        // consume-first ranks by soonest weekly reset; a below-threshold
        // target must reset strictly sooner than where we are.
        let active_reset_ts = if consume_first {
            seven_day_reset_ts(dict(a.usage, a.current), a.now)
        } else {
            None
        };
        // One binding window per account under THIS snapshot's lines.
        let mut bindings: BTreeMap<&str, Option<BindingWindow>> = BTreeMap::new();
        for num in a
            .oauth_candidates
            .iter()
            .map(String::as_str)
            .chain([a.current])
        {
            bindings.insert(
                num,
                self.binding(dict(a.usage, num), settings, thresholds.get(num)),
            );
        }
        let active_binding = bindings[a.current].clone();
        // Policy headroom against the active's own lines, for the hysteresis
        // gate and the sort keys; raw when it reports no window.
        let active_lh = match &active_binding {
            Some(b) => Some(b.line_headroom),
            None => a.active_headroom,
        };
        // When NOTHING is under its lines, "land somewhere healthy" has no
        // answer, and holding out for one costs the session. In that state
        // the landing rule is dropped and every strategy ranks by the most
        // room left before a limit: RAW headroom over every gating window,
        // whatever lines they carry.
        //
        // Not by soonest reset: ranking a nearly spent account ahead of one
        // with room because its window rolls over first lands on it at
        // 98-99%. Measured over 32h of a 28-account fleet: every one of 18
        // switches onto a target already at 95% or more came through that
        // ranking. A reset only breaks an exact room tie.
        //
        // Not by line headroom either: past its lines an account's line
        // headroom is rescaled by how much room its line reserved, so a 96%
        // account on a 95 line scores 8 against an 85% account on an 80
        // line's 7.5 (global 90), landing four points from a hard limit.
        //
        // Deliberately narrow: it engages only when every measured OAuth
        // candidate is at/over its own lines. A proactive move needs the
        // active over its lines too; the escapes leave whatever the active
        // reads, so for them the candidates alone decide.
        let over_by_account: BTreeMap<String, Option<bool>> = bindings
            .iter()
            .map(|(n, b)| ((*n).to_owned(), b.as_ref().map(BindingWindow::over)))
            .collect();
        let all_above = if matches!(trigger, "at-limit" | "failover") {
            every_candidate_above_threshold(a.oauth_candidates, &over_by_account)
        } else {
            every_account_above_threshold(
                a.oauth_candidates,
                &over_by_account,
                active_binding.as_ref().map(BindingWindow::over),
            )
        };
        let most_room = |num: &str, h: f64| -> Vec<f64> {
            // Most raw headroom, the binding window's reset breaking an
            // exact tie.
            vec![
                -h,
                binding_recovery_ts(dict(a.usage, num), &self.models, a.now, None, None, None),
            ]
        };

        let mut qualifying = Vec::new();
        let mut any_known = false;
        for num in a.oauth_candidates {
            let Some(h) = a.headroom.get(num).copied().flatten() else {
                continue;
            };
            any_known = true; // it EXISTS and is readable either way
            if h <= 0.0 {
                continue; // itself at its limit: never a target
            }
            if Some(num.as_str()) == a.no_return {
                continue; // the account we just left; see no_return_account
            }
            let binding = bindings[num.as_str()].as_ref();
            let line = thresholds.get(num);
            let value = dict(a.usage, num);
            let lh = binding.map_or(h, |b| b.line_headroom);
            let room = self
                .room(value, settings, line)
                .unwrap_or(line - (100.0 - h));
            let over = binding.map_or((100.0 - h) >= line, BindingWindow::over);
            let reset_ts = if consume_first || weekly_first {
                seven_day_reset_ts(value, a.now)
            } else {
                None
            };
            if matches!(trigger, "proactive" | "consume-first") {
                // Landing must be healthy: an account at/over any of its own
                // lines would re-trigger on the very next tick. At-limit and
                // failover are escapes that skip this whole block.
                if over && !all_above {
                    continue;
                }
                if all_above {
                    // Checked before the strategies: with nothing under its
                    // lines the strategy question is moot.
                    if !all_above_margin_met(h, a.active_headroom.unwrap_or(0.0)) {
                        continue;
                    }
                } else if consume_first {
                    // Below the threshold, only move to accounts whose weekly
                    // window resets sooner than the active one.
                    if trigger == "consume-first"
                        && match (reset_ts, active_reset_ts) {
                            (Some(r), Some(ar)) => r >= ar,
                            _ => true,
                        }
                    {
                        continue;
                    }
                    // ...and only with room to spend it: the cooldown this
                    // move starts would otherwise hold auto on a target a few
                    // points short of its line (measured: 5h 85% under a 90
                    // line, landed on, 92/93/99% held by cooldown, the
                    // session limit hit at 100%).
                    if trigger == "consume-first" && room < settings.hysteresis_pct {
                        continue;
                    }
                } else if a.active_headroom.is_some() {
                    // best: beat the active by the full hysteresis margin, in
                    // policy headroom (a 7d 93% candidate under a 97 line
                    // beats a 5h 95% active under 85).
                    if lh - active_lh.unwrap_or(0.0) < settings.hysteresis_pct {
                        continue;
                    }
                }
            }
            let mut key: Vec<f64> = if all_above {
                // Every trigger, escapes included: the reset of the window
                // the room is measured on breaks an exact room tie.
                most_room(num, h)
            } else if consume_first || (weekly_first && trigger == "proactive") {
                // Soonest weekly reset first (unknown last), most policy
                // headroom breaks ties. A forced (proactive) move first
                // prefers targets with the hysteresis margin of room.
                let tight = trigger == "proactive" && room < settings.hysteresis_pct;
                vec![flag(tight), reset_ts.unwrap_or(f64::INFINITY), -lh]
            } else {
                vec![-lh]
            };
            if matches!(trigger, "at-limit" | "failover") && !all_above {
                // Escapes skip the landing gate (any account with real
                // headroom beats a dead one) but still prefer a target below
                // its lines: ranking by weekly reset alone escaped onto an
                // account at Fable 94% of a 90 line while one at 1% / 3% was
                // free (#305).
                if !consume_first {
                    key.insert(0, flag(over));
                } else if !over && room >= settings.hysteresis_pct {
                    key.insert(0, 0.0);
                } else {
                    // Without room the reset order would take 7d 97.9% under
                    // a 98 line over 44%: most raw headroom instead.
                    let mut k = vec![1.0, flag(over)];
                    k.extend(most_room(num, h));
                    key = k;
                }
            }
            qualifying.push((Key(key), num.clone()));
        }
        (sorted(qualifying), any_known, active_reset_ts)
    }

    /// The account this engine most recently left, while it is still barred.
    ///
    /// NEVER UNDO THE PREVIOUS MOVE. Each anti-flap margin is measured
    /// against the ACTIVE, and burn changes the active, so a burning pair can
    /// clear the margin in both directions (measured, only the active
    /// burning: `[1, 2, 1, 2]` where one move was due).
    ///
    /// SCOPED like every sibling gate: `at-limit` and `failover` skip the
    /// anti-flap gates by design (unscoped, this stranded a 2-account fleet on
    /// an exhausted active with the peer at 0%).
    ///
    /// AND SCOPED TO THE ENGINE'S OWN LANDING (`lastSwitchTo == current`):
    /// once the user switches by hand the move is already undone, so the bar
    /// protects nothing. A state record without `lastSwitchTo` cannot prove
    /// the engine moved away, so it keeps the bar.
    ///
    /// RELEASED when the account we left now beats us by the margin the
    /// all-above ranking uses ([`all_above_margin_met`]), but only if it has
    /// actually `recovered` ([`AutoSwitchEngine::left_account_recovered`]):
    /// the ratio compares against the active, which burns, so ungated it comes
    /// true on a target that has done nothing.
    ///
    /// The leaves-nothing release is not here: the tick ranks with the bar
    /// and re-ranks without it when that is empty and the barred account
    /// recovered, which is exact by construction.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn no_return_account(
        &self,
        trigger: &str,
        state: &State,
        headroom: &Headroom,
        active_headroom: Option<f64>,
        recovered: bool,
        settings: &AutoSwitchSettings,
        current: Option<&str>,
        usage: &Usage,
        thresholds: Option<&ThresholdMap>,
    ) -> Option<String> {
        let global = ThresholdMap::new(Default::default(), settings.threshold);
        let thresholds = thresholds.unwrap_or(&global);
        let came_from = state.get("lastSwitchFrom").filter(|v| !v.is_null())?;
        if !matches!(trigger, "proactive" | "consume-first") {
            return None;
        }
        // Only while we are still standing where that switch put us. `str`
        // on both sides: `lastSwitchTo` is written as a string, while
        // `lastSwitchFrom` is the switch payload's integer.
        if let (Some(landed_on), Some(current)) =
            (state.get("lastSwitchTo").filter(|v| !v.is_null()), current)
            && value_str(landed_on) != current
        {
            return None;
        }
        let barred = value_str(came_from);
        if !recovered {
            return Some(barred); // the ratio below burns true on its own
        }
        if let Some(left_headroom) = headroom.get(&barred).copied().flatten() {
            match active_headroom {
                Some(active) => {
                    if all_above_margin_met(left_headroom, active) {
                        return None; // beats us outright; not a flip
                    }
                }
                None => {
                    // An unreadable active must not be scored as "the peer
                    // does not beat it": would the ranking accept the peer as
                    // a landing spot?
                    let left =
                        self.binding(dict(usage, &barred), settings, thresholds.get(&barred));
                    if left.is_some_and(|b| !b.over()) {
                        return None;
                    }
                }
            }
        }
        Some(barred)
    }

    /// Is the account we left a better proposition than when we left it?
    ///
    /// This is the release the bar needs and the ranking cannot supply. A bar
    /// that leaves nothing is a stall, but "leaves nothing" is also what
    /// every flap looks like on two accounts, so lifting on emptiness alone
    /// lifts always. The distinction is between the present and the moment
    /// of departure, which is why a switch records that moment
    /// (`leftHeadroom` / `leftRecoveryAt` / `leftTrigger`) alongside
    /// `lastSwitchFrom`. Measured on the walk this guard exists for, the
    /// barred account was IDENTICAL at every return; only the active had
    /// changed.
    ///
    /// FAILOVER FIRST (and `active-stale`, which left with no trusted
    /// baseline either): severity was unmeasured at departure, so two legs
    /// read only current state. `landing`: the peer is under every one of
    /// its own lines, the landing gate the ranking runs. `recovery`: the
    /// peer's binding reset is meaningfully sooner ([`RECOVERY_HYSTERESIS_S`])
    /// than the active's, needed because `landing` is unsatisfiable whenever
    /// the fleet is all-spent. The active's reset must be finite, or the peer
    /// within [`RECOVERY_HORIZON_S`]: `inf` means both "never" and "unknown".
    /// An `active-stale` departure's peer must also have been read
    /// successfully since: until then the number it shows is the one that
    /// was not trusted.
    ///
    /// THE ORDINARY PATH has a real baseline, so three legs, each with the
    /// margin its axis already uses; burn cannot manufacture any of them:
    ///
    /// ```text
    /// dominance   > active x HORIZON_HEADROOM_RATIO + SPENT_HEADROOM_PCT
    ///             against the ACTIVE (a peer left for another reason, e.g.
    ///             consume-first's reset ordering, can dominate from the
    ///             start; measured on the flap fleet, the bare ratio flips at
    ///             active=1.8 pts purely from burn, with the margin it stays
    ///             false through 1.6)
    /// headroom    + SPENT_HEADROOM_PCT against the DEPARTURE baseline
    /// recovery    - RECOVERY_HYSTERESIS_S against the DEPARTURE baseline
    /// ```
    ///
    /// An unreadable active falls back to the landing test, as failover's
    /// does. NO SNAPSHOT MEANS RELEASE: a record without `leftHeadroom`
    /// carries no evidence, and a permanent persisted lockout is the worse
    /// failure.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn left_account_recovered(
        &self,
        state: &State,
        usage: &Usage,
        headroom: &Headroom,
        active_headroom: Option<f64>,
        settings: &AutoSwitchSettings,
        now: f64,
        current: Option<&str>,
        thresholds: Option<&ThresholdMap>,
        entries: Option<&BTreeMap<String, UsageEntry>>,
    ) -> bool {
        let global = ThresholdMap::new(Default::default(), settings.threshold);
        let thresholds = thresholds.unwrap_or(&global);
        let Some(came_from) = state.get("lastSwitchFrom").filter(|v| !v.is_null()) else {
            return true;
        };
        let barred = value_str(came_from);
        if !state.contains_key("leftHeadroom") {
            return true; // pre-upgrade record: genuinely no evidence
        }
        let h = headroom.get(&barred).copied().flatten();
        let left_headroom = state.get("leftHeadroom").and_then(number);
        let left_recovery = state.get("leftRecoveryAt").and_then(number);
        let left_trigger = state.get("leftTrigger").and_then(Value::as_str);
        if left_trigger == Some("active-stale")
            && let Some(entries) = entries
        {
            match entries.get(&barred) {
                Some(left) if left.consecutive_failures == 0 => {}
                _ => return false,
            }
        }
        let is_failover_snapshot = match state.get("leftTrigger").filter(|v| !v.is_null()) {
            Some(_) => matches!(left_trigger, Some("failover" | "active-stale")),
            None => left_headroom.is_none() && left_recovery.is_none(),
        };
        let recovery_ts = |num: Option<&str>| match num {
            Some(num) => binding_recovery_ts(
                dict(usage, num),
                &self.models,
                now,
                Some(thresholds.get(num)),
                settings.weekly_threshold,
                Some(settings.threshold),
            ),
            None => binding_recovery_ts(
                None,
                &self.models,
                now,
                Some(settings.threshold),
                settings.weekly_threshold,
                Some(settings.threshold),
            ),
        };
        let peer_lands = || {
            self.binding(dict(usage, &barred), settings, thresholds.get(&barred))
                .is_some_and(|b| !b.over())
        };
        if is_failover_snapshot {
            if peer_lands() {
                return true;
            }
            let peer_recovery_ts = recovery_ts(Some(&barred));
            let active_recovery_ts = recovery_ts(current);
            return (active_recovery_ts.is_finite()
                || peer_recovery_ts - now <= RECOVERY_HORIZON_S)
                && peer_recovery_ts < active_recovery_ts - RECOVERY_HYSTERESIS_S;
        }
        if let Some(h) = h {
            match active_headroom {
                Some(active) => {
                    if h > active * HORIZON_HEADROOM_RATIO + SPENT_HEADROOM_PCT {
                        return true;
                    }
                }
                None => {
                    if peer_lands() {
                        return true;
                    }
                }
            }
        }
        if let (Some(left), Some(h)) = (left_headroom, h)
            && h >= (left + SPENT_HEADROOM_PCT).min(100.0)
        {
            return true;
        }
        // `null` is the JSON spelling of "unknown or already past" (`inf`):
        // moving off it onto a real reset IS the improvement.
        let was = left_recovery.unwrap_or(f64::INFINITY);
        recovery_ts(Some(&barred)) < was - RECOVERY_HYSTERESIS_S
    }
}

/// A JSON number as `f64` (booleans are not numbers in JSON).
pub(crate) fn number(v: &Value) -> Option<f64> {
    v.as_f64()
}

/// `str(value)` for an account number stored as a string or an integer.
pub(crate) fn value_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}
