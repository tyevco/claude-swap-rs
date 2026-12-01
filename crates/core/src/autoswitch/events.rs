//! The engine's typed events and their JSON-lines shape (`cswap auto --json`).
//!
//! Every payload carries `schemaVersion`, `event` (the kind) and `ts`, then the
//! kind's own fields. The contract is additive: consumers ignore unknown kinds
//! and unknown fields.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::json_output::SCHEMA_VERSION;
use crate::lines::binding_window;
use crate::oauth::Window;
use crate::pyjson;

use super::pct_label;

/// One event: when it happened and what it says.
#[derive(Debug, Clone, PartialEq)]
pub struct AutoSwitchEvent {
    /// ISO-8601 UTC, to the second (`2026-01-01T00:00:00Z`).
    pub ts: String,
    pub kind: EventKind,
}

/// The event kinds. Each variant's doc names its `event` string.
#[derive(Debug, Clone, PartialEq)]
pub enum EventKind {
    /// `poll`: what one tick read.
    Poll {
        /// `{"number", "email"}`, or `None` with no active account.
        active: Option<Value>,
        /// Account number -> headroom pct (`None` = unknown).
        headroom: BTreeMap<String, Option<f64>>,
        threshold: f64,
        /// Account number -> last fetch-error cause (`http-429`, `timeout`)
        /// for accounts whose usage is unknown this tick.
        fetch_errors: BTreeMap<String, String>,
        /// Account number -> ordered window label -> utilization pct ("5h",
        /// "7d", then the configured per-model names). The binding pct alone
        /// hides which window binds.
        windows: BTreeMap<String, Vec<(String, f64)>>,
        /// The weekly windows' switch line when one is configured;
        /// `threshold` stays the 5h window's. Every pct above is raw.
        weekly_threshold: Option<f64>,
    },
    /// `switch`. `trigger` is one of `proactive`, `at-limit`, `failover`,
    /// `consume-first`, `priority`, `active-stale`, `fallback-return`.
    Switch {
        trigger: String,
        from: Option<Value>,
        to: Option<Value>,
        warnings: Vec<Value>,
        dry_run: bool,
    },
    /// `no-switch`.
    NoSwitch { reason: String, detail: String },
    /// `account-quarantined`.
    Quarantined {
        number: String,
        email: String,
        reason: String,
    },
    /// `account-unquarantined`.
    Unquarantined {
        number: String,
        email: String,
        reason: String,
    },
    /// `all-exhausted`.
    AllExhausted { earliest_reset_at: Option<String> },
    /// `sleep`.
    Sleep { seconds: f64, until: String },
    /// `error`.
    Error { message: String, transient: bool },
    /// `config-warning`: a value that is syntactically fine but provably
    /// inert (an `autoswitch.model` name no account reports). Not an error:
    /// the engine keeps running on the axes that do exist.
    ConfigWarning { message: String },
}

impl AutoSwitchEvent {
    /// The `event` string.
    pub fn kind_name(&self) -> &'static str {
        match &self.kind {
            EventKind::Poll { .. } => "poll",
            EventKind::Switch { .. } => "switch",
            EventKind::NoSwitch { .. } => "no-switch",
            EventKind::Quarantined { .. } => "account-quarantined",
            EventKind::Unquarantined { .. } => "account-unquarantined",
            EventKind::AllExhausted { .. } => "all-exhausted",
            EventKind::Sleep { .. } => "sleep",
            EventKind::Error { .. } => "error",
            EventKind::ConfigWarning { .. } => "config-warning",
        }
    }

    /// The no-switch reason, for a `no-switch` event.
    pub fn reason(&self) -> Option<&str> {
        match &self.kind {
            EventKind::NoSwitch { reason, .. } => Some(reason),
            _ => None,
        }
    }

    /// The JSON-lines payload.
    pub fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("schemaVersion".into(), json!(SCHEMA_VERSION));
        out.insert("event".into(), json!(self.kind_name()));
        out.insert("ts".into(), json!(self.ts));
        match &self.kind {
            EventKind::Poll {
                active,
                headroom,
                threshold,
                fetch_errors,
                windows,
                weekly_threshold,
            } => {
                out.insert("active".into(), active.clone().unwrap_or(Value::Null));
                out.insert(
                    "headroomPct".into(),
                    Value::Object(
                        headroom
                            .iter()
                            .map(|(k, v)| (k.clone(), v.map_or(Value::Null, |h| json!(h))))
                            .collect(),
                    ),
                );
                out.insert("threshold".into(), json!(threshold));
                if !fetch_errors.is_empty() {
                    out.insert("fetchErrors".into(), json!(fetch_errors));
                }
                if !windows.is_empty() {
                    out.insert(
                        "windowsPct".into(),
                        Value::Object(
                            windows
                                .iter()
                                .map(|(num, wins)| {
                                    let wins: Map<String, Value> =
                                        wins.iter().map(|(l, p)| (l.clone(), json!(p))).collect();
                                    (num.clone(), Value::Object(wins))
                                })
                                .collect(),
                        ),
                    );
                }
                if let Some(w) = weekly_threshold {
                    out.insert("weeklyThreshold".into(), json!(w));
                }
            }
            EventKind::Switch {
                trigger,
                from,
                to,
                warnings,
                dry_run,
            } => {
                out.insert("trigger".into(), json!(trigger));
                out.insert("from".into(), from.clone().unwrap_or(Value::Null));
                out.insert("to".into(), to.clone().unwrap_or(Value::Null));
                out.insert("warnings".into(), Value::Array(warnings.clone()));
                out.insert("dryRun".into(), json!(dry_run));
            }
            EventKind::NoSwitch { reason, detail } => {
                out.insert("reason".into(), json!(reason));
                out.insert("detail".into(), json!(detail));
            }
            EventKind::Quarantined {
                number,
                email,
                reason,
            }
            | EventKind::Unquarantined {
                number,
                email,
                reason,
            } => {
                out.insert("number".into(), json!(number));
                out.insert("email".into(), json!(email));
                out.insert("reason".into(), json!(reason));
            }
            EventKind::AllExhausted { earliest_reset_at } => {
                out.insert("earliestResetAt".into(), json!(earliest_reset_at));
            }
            EventKind::Sleep { seconds, until } => {
                out.insert("seconds".into(), json!(pyjson::round_ndigits(*seconds, 1)));
                out.insert("until".into(), json!(until));
            }
            EventKind::Error { message, transient } => {
                out.insert("message".into(), json!(message));
                out.insert("transient".into(), json!(transient));
            }
            EventKind::ConfigWarning { message } => {
                out.insert("message".into(), json!(message));
            }
        }
        Value::Object(out)
    }

    /// The event a [`Self::to_json`] payload describes: the inverse, for
    /// reading `cswap auto --json` output back (the tray reads the background
    /// service's log). `None` for anything that is not an event payload or
    /// is an unknown kind.
    pub fn from_json(v: &Value) -> Option<AutoSwitchEvent> {
        let obj = v.as_object()?;
        let ts = obj.get("ts")?.as_str()?.to_string();
        let s = |k: &str| obj.get(k).and_then(Value::as_str).map(str::to_owned);
        let f = |k: &str| obj.get(k).and_then(Value::as_f64);
        let opt = |k: &str| obj.get(k).filter(|v| !v.is_null()).cloned();
        let kind = match obj.get("event")?.as_str()? {
            "poll" => EventKind::Poll {
                active: opt("active"),
                headroom: obj
                    .get("headroomPct")
                    .and_then(Value::as_object)
                    .map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_f64())).collect())
                    .unwrap_or_default(),
                threshold: f("threshold").unwrap_or_default(),
                fetch_errors: obj
                    .get("fetchErrors")
                    .and_then(Value::as_object)
                    .map(|m| {
                        m.iter()
                            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                            .collect()
                    })
                    .unwrap_or_default(),
                windows: obj
                    .get("windowsPct")
                    .and_then(Value::as_object)
                    .map(|m| {
                        m.iter()
                            .map(|(num, wins)| {
                                let wins = wins
                                    .as_object()
                                    .map(|w| {
                                        w.iter()
                                            .filter_map(|(l, p)| Some((l.clone(), p.as_f64()?)))
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                (num.clone(), wins)
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                weekly_threshold: f("weeklyThreshold"),
            },
            "switch" => EventKind::Switch {
                trigger: s("trigger").unwrap_or_default(),
                from: opt("from"),
                to: opt("to"),
                warnings: obj
                    .get("warnings")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                dry_run: obj.get("dryRun").and_then(Value::as_bool).unwrap_or(false),
            },
            "no-switch" => EventKind::NoSwitch {
                reason: s("reason").unwrap_or_default(),
                detail: s("detail").unwrap_or_default(),
            },
            kind @ ("account-quarantined" | "account-unquarantined") => {
                let (number, email, reason) = (
                    s("number").unwrap_or_default(),
                    s("email").unwrap_or_default(),
                    s("reason").unwrap_or_default(),
                );
                if kind == "account-quarantined" {
                    EventKind::Quarantined {
                        number,
                        email,
                        reason,
                    }
                } else {
                    EventKind::Unquarantined {
                        number,
                        email,
                        reason,
                    }
                }
            }
            "all-exhausted" => EventKind::AllExhausted {
                earliest_reset_at: s("earliestResetAt"),
            },
            "sleep" => EventKind::Sleep {
                seconds: f("seconds").unwrap_or_default(),
                until: s("until").unwrap_or_default(),
            },
            "error" => EventKind::Error {
                message: s("message").unwrap_or_default(),
                transient: obj
                    .get("transient")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            },
            "config-warning" => EventKind::ConfigWarning {
                message: s("message").unwrap_or_default(),
            },
            _ => return None,
        };
        Some(AutoSwitchEvent { ts, kind })
    }

    /// The human line the CLI prints.
    pub fn human(&self) -> String {
        match &self.kind {
            EventKind::Poll { .. } => self.poll_human(),
            EventKind::Switch {
                trigger,
                from,
                to,
                dry_run,
                ..
            } => {
                let src = match from {
                    Some(f) => format!("Account-{}", display(f.get("number"))),
                    None => "(none)".into(),
                };
                let dst = match to {
                    Some(t) => format!(
                        "Account-{} ({})",
                        display(t.get("number")),
                        display(t.get("email"))
                    ),
                    None => "?".into(),
                };
                let prefix = if *dry_run {
                    "[dry-run] would switch"
                } else {
                    "Switched"
                };
                format!("{prefix} {src} -> {dst} ({trigger})")
            }
            EventKind::NoSwitch { reason, detail } => {
                if detail.is_empty() {
                    format!("no switch: {reason}")
                } else {
                    format!("no switch: {reason} ({detail})")
                }
            }
            EventKind::Quarantined {
                number,
                email,
                reason,
            } => format!(
                "Account-{number} ({email}) quarantined: {reason}. Log in with it and run \
                 'cswap --add-account --slot {number}' to recover."
            ),
            EventKind::Unquarantined {
                number,
                email,
                reason,
            } => format!("Account-{number} ({email}) back in rotation ({reason})"),
            EventKind::AllExhausted { earliest_reset_at } => match earliest_reset_at {
                Some(at) => format!("all accounts exhausted; earliest reset {at}"),
                None => "all accounts exhausted; no reset time known".into(),
            },
            EventKind::Sleep { seconds, until } => {
                format!("sleeping {:.0}m (until {until})", seconds / 60.0)
            }
            EventKind::Error { message, transient } => {
                if *transient {
                    format!("error: {message} (will retry)")
                } else {
                    format!("error: {message}")
                }
            }
            EventKind::ConfigWarning { message } => format!("warning: {message}"),
        }
    }

    fn poll_human(&self) -> String {
        let EventKind::Poll {
            active,
            headroom,
            threshold,
            fetch_errors,
            windows,
            weekly_threshold,
        } = &self.kind
        else {
            unreachable!()
        };
        let Some(active) = active else {
            return "poll: no active account".into();
        };
        let num = display(active.get("number"));
        let describe = |n: &str| -> String {
            if let Some(wins) = windows.get(n).filter(|w| !w.is_empty()) {
                return wins
                    .iter()
                    .map(|(name, pct)| format!("{name} {pct:.0}%"))
                    .collect::<Vec<_>>()
                    .join(" · ");
            }
            if let Some(Some(h)) = headroom.get(n) {
                return format!("{:.0}%", 100.0 - h);
            }
            match fetch_errors.get(n) {
                Some(err) => format!("? ({err})"),
                None => "?".into(),
            }
        };
        let mut line = *threshold;
        let used = if let Some(wins) = windows.get(&num).filter(|w| !w.is_empty()) {
            // Name the binding window and quote ITS line: "93% used (switch
            // at 85%)" reads as a contradiction once the weekly window has a
            // line of its own. Same rule as the engine's trigger.
            let ws: Vec<Window> = wins
                .iter()
                .map(|(label, pct)| Window {
                    label: label.clone(),
                    pct: *pct,
                    resets_at: None,
                })
                .collect();
            let binding = binding_window(&ws, *threshold, *weekly_threshold, None)
                .expect("a non-empty window list binds");
            line = binding.line;
            format!("{} {:.0}% used", binding.label, binding.pct)
        } else if let Some(Some(h)) = headroom.get(&num) {
            format!("{:.0}% used", 100.0 - h)
        } else {
            match fetch_errors.get(&num) {
                Some(err) => format!("usage unknown ({err})"),
                None => "usage unknown".into(),
            }
        };
        let others: Vec<String> = headroom
            .keys()
            .filter(|n| **n != num)
            .map(|n| format!("#{n}: {}", describe(n)))
            .collect();
        let tail = if others.is_empty() {
            String::new()
        } else {
            format!(" | others: {}", others.join(", "))
        };
        format!(
            "Account-{num} ({}): {used} (switch at {}%){tail}",
            display(active.get("email")),
            pct_label(line)
        )
    }
}

/// A JSON scalar as Python's f-string shows it (`None` for absent).
fn display(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".into(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: EventKind) -> AutoSwitchEvent {
        AutoSwitchEvent {
            ts: "2026-01-01T00:00:00Z".into(),
            kind,
        }
    }

    #[test]
    fn from_json_inverts_to_json() {
        let events = [
            ev(EventKind::Poll {
                active: Some(json!({"number": "1", "email": "a@x.io"})),
                headroom: BTreeMap::from([("1".into(), Some(12.5)), ("2".into(), None)]),
                threshold: 90.0,
                fetch_errors: BTreeMap::from([("2".into(), "http-429".into())]),
                windows: BTreeMap::from([(
                    "1".into(),
                    vec![("7d".into(), 40.0), ("5h".into(), 87.5)],
                )]),
                weekly_threshold: Some(97.0),
            }),
            ev(EventKind::Switch {
                trigger: "proactive".into(),
                from: Some(json!({"number": 1})),
                to: Some(json!({"number": "2", "email": "b@x.io"})),
                warnings: vec![json!("w")],
                dry_run: false,
            }),
            ev(EventKind::NoSwitch {
                reason: "below-threshold".into(),
                detail: "5h 10%".into(),
            }),
            ev(EventKind::Quarantined {
                number: "3".into(),
                email: "c@x.io".into(),
                reason: "dead".into(),
            }),
            ev(EventKind::Unquarantined {
                number: "3".into(),
                email: "c@x.io".into(),
                reason: "healed".into(),
            }),
            ev(EventKind::AllExhausted {
                earliest_reset_at: None,
            }),
            ev(EventKind::Sleep {
                seconds: 600.0,
                until: "x".into(),
            }),
            ev(EventKind::Error {
                message: "timeout".into(),
                transient: true,
            }),
            ev(EventKind::ConfigWarning {
                message: "m".into(),
            }),
        ];
        for e in events {
            let text = pyjson::dumps(&e.to_json());
            let back: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(AutoSwitchEvent::from_json(&back), Some(e));
        }
        assert_eq!(
            AutoSwitchEvent::from_json(&json!({"event": "new-kind", "ts": "t"})),
            None
        );
        assert_eq!(
            AutoSwitchEvent::from_json(&json!({"schemaVersion": 1, "error": {"type": "X"}})),
            None
        );
    }
}
