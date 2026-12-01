//! The tray menu as data: built from a snapshot and the settings, rendered by
//! `app.rs`. Ports `menubar.py`'s `rebuild_menu` and its submenus.
//!
//! Every clickable row carries an [`Action`], whose [`Action::id`] is the menu
//! item id; [`Action::parse`] turns a click back into the action. The
//! dashboard's application menu ([`crate::app_menu`]) uses the same actions
//! and nodes, so a click means the same thing from either menu.

use cswap_core::models::AccountsSnapshot;

use crate::format::{self, account_name};
use crate::settings::{AUTO_THRESHOLD_CHOICES, REFRESH_CHOICES, TITLE_PCT_CHOICES, TraySettings};

/// What a menu click does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    RestartEngine,
    SwitchTo(String),
    Rotate,
    Best,
    NextAvailable,
    AddSignIn,
    AddCurrent,
    AddToken,
    ToggleDisabled(String),
    ToggleFallback(String),
    Remove(String),
    RefreshCredentials,
    OpenLog,
    ToggleShowName,
    TitlePct(String),
    ToggleTitleScoped,
    ToggleTitleCountdown,
    Interval(u64),
    ToggleAutoSwitch,
    Threshold(u32),
    ToggleStartAtLogin,
    OpenDashboard,
    HideDashboard,
    RefreshNow,
    Quit,
    /// Turn the background service on (install) or off (uninstall).
    ToggleService,
    ServiceInstall,
    ServiceUninstall,
    ServiceStart,
    ServiceStop,
    ServiceRestart,
    /// Open the dashboard on a view (`overview`, `switch`, `watch`, `auto`, `settings`).
    Navigate(String),
    /// Set `autoswitch.strategy`.
    Strategy(String),
    /// One dry-run engine tick, shown in the Auto view.
    RunCheckNow,
    /// The Settings view (the app menu's Settings…; View ▸ Settings is
    /// `Navigate("settings")`, kept apart so no menu holds one id twice).
    OpenSettings,
    OpenDocs,
    Minimize,
    BringToFront,
    /// Check GitHub releases for a newer app now.
    CheckForUpdates,
    /// Install the update on offer and relaunch (or open the release page
    /// where this copy cannot install it).
    InstallUpdate,
}

impl Action {
    pub fn id(&self) -> String {
        match self {
            Action::RestartEngine => "restart-engine".into(),
            Action::SwitchTo(n) => format!("switch-to:{n}"),
            Action::Rotate => "rotate".into(),
            Action::Best => "best".into(),
            Action::NextAvailable => "next-available".into(),
            Action::AddSignIn => "add-signin".into(),
            Action::AddCurrent => "add-current".into(),
            Action::AddToken => "add-token".into(),
            Action::ToggleDisabled(n) => format!("toggle-disabled:{n}"),
            Action::ToggleFallback(n) => format!("toggle-fallback:{n}"),
            Action::Remove(n) => format!("remove:{n}"),
            Action::RefreshCredentials => "refresh-credentials".into(),
            Action::OpenLog => "open-log".into(),
            Action::ToggleShowName => "toggle-show-name".into(),
            Action::TitlePct(m) => format!("title-pct:{m}"),
            Action::ToggleTitleScoped => "toggle-title-scoped".into(),
            Action::ToggleTitleCountdown => "toggle-title-countdown".into(),
            Action::Interval(s) => format!("interval:{s}"),
            Action::ToggleAutoSwitch => "toggle-auto-switch".into(),
            Action::Threshold(p) => format!("threshold:{p}"),
            Action::ToggleStartAtLogin => "toggle-start-at-login".into(),
            Action::OpenDashboard => "open-dashboard".into(),
            Action::HideDashboard => "hide-dashboard".into(),
            Action::RefreshNow => "refresh-now".into(),
            Action::Quit => "quit".into(),
            Action::ToggleService => "toggle-service".into(),
            Action::ServiceInstall => "service-install".into(),
            Action::ServiceUninstall => "service-uninstall".into(),
            Action::ServiceStart => "service-start".into(),
            Action::ServiceStop => "service-stop".into(),
            Action::ServiceRestart => "service-restart".into(),
            Action::Navigate(v) => format!("navigate:{v}"),
            Action::Strategy(s) => format!("strategy:{s}"),
            Action::RunCheckNow => "run-check-now".into(),
            Action::OpenSettings => "open-settings".into(),
            Action::OpenDocs => "open-docs".into(),
            Action::Minimize => "minimize".into(),
            Action::BringToFront => "bring-to-front".into(),
            Action::CheckForUpdates => "check-for-updates".into(),
            Action::InstallUpdate => "install-update".into(),
        }
    }

    pub fn parse(id: &str) -> Option<Action> {
        let (head, arg) = match id.split_once(':') {
            Some((h, a)) => (h, Some(a.to_owned())),
            None => (id, None),
        };
        Some(match (head, arg) {
            ("restart-engine", None) => Action::RestartEngine,
            ("switch-to", Some(n)) => Action::SwitchTo(n),
            ("rotate", None) => Action::Rotate,
            ("best", None) => Action::Best,
            ("next-available", None) => Action::NextAvailable,
            ("add-signin", None) => Action::AddSignIn,
            ("add-current", None) => Action::AddCurrent,
            ("add-token", None) => Action::AddToken,
            ("toggle-disabled", Some(n)) => Action::ToggleDisabled(n),
            ("toggle-fallback", Some(n)) => Action::ToggleFallback(n),
            ("remove", Some(n)) => Action::Remove(n),
            ("refresh-credentials", None) => Action::RefreshCredentials,
            ("open-log", None) => Action::OpenLog,
            ("toggle-show-name", None) => Action::ToggleShowName,
            ("title-pct", Some(m)) => Action::TitlePct(m),
            ("toggle-title-scoped", None) => Action::ToggleTitleScoped,
            ("toggle-title-countdown", None) => Action::ToggleTitleCountdown,
            ("interval", Some(s)) => Action::Interval(s.parse().ok()?),
            ("toggle-auto-switch", None) => Action::ToggleAutoSwitch,
            ("threshold", Some(p)) => Action::Threshold(p.parse().ok()?),
            ("toggle-start-at-login", None) => Action::ToggleStartAtLogin,
            ("open-dashboard", None) => Action::OpenDashboard,
            ("hide-dashboard", None) => Action::HideDashboard,
            ("refresh-now", None) => Action::RefreshNow,
            ("quit", None) => Action::Quit,
            ("toggle-service", None) => Action::ToggleService,
            ("service-install", None) => Action::ServiceInstall,
            ("service-uninstall", None) => Action::ServiceUninstall,
            ("service-start", None) => Action::ServiceStart,
            ("service-stop", None) => Action::ServiceStop,
            ("service-restart", None) => Action::ServiceRestart,
            ("navigate", Some(v)) => Action::Navigate(v),
            ("strategy", Some(s)) => Action::Strategy(s),
            ("run-check-now", None) => Action::RunCheckNow,
            ("open-settings", None) => Action::OpenSettings,
            ("open-docs", None) => Action::OpenDocs,
            ("minimize", None) => Action::Minimize,
            ("bring-to-front", None) => Action::BringToFront,
            ("check-for-updates", None) => Action::CheckForUpdates,
            ("install-update", None) => Action::InstallUpdate,
            _ => return None,
        })
    }
}

/// One menu row.
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    /// `action: None` is an inert, greyed-out row. `checked: Some` renders a
    /// check item.
    Item {
        label: String,
        action: Option<Action>,
        checked: Option<bool>,
    },
    Separator,
    Submenu {
        label: String,
        children: Vec<Node>,
    },
    /// A clickable row with a keyboard shortcut (`CmdOrCtrl+R`).
    Shortcut {
        label: String,
        action: Action,
        accel: &'static str,
    },
    /// A row the OS provides (Edit's Copy, macOS's Hide, ...).
    Predefined(Predefined),
}

/// The OS-provided rows the application menu uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Predefined {
    About,
    Hide,
    HideOthers,
    ShowAll,
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
}

impl Node {
    pub(crate) fn shortcut(label: impl Into<String>, action: Action, accel: &'static str) -> Node {
        Node::Shortcut {
            label: label.into(),
            action,
            accel,
        }
    }
    pub(crate) fn item(label: impl Into<String>, action: Action) -> Node {
        Node::Item {
            label: label.into(),
            action: Some(action),
            checked: None,
        }
    }
    pub(crate) fn check(label: impl Into<String>, action: Action, checked: bool) -> Node {
        Node::Item {
            label: label.into(),
            action: Some(action),
            checked: Some(checked),
        }
    }
    pub(crate) fn inert(label: impl Into<String>) -> Node {
        Node::Item {
            label: label.into(),
            action: None,
            checked: None,
        }
    }
    pub(crate) fn submenu(label: impl Into<String>, children: Vec<Node>) -> Node {
        Node::Submenu {
            label: label.into(),
            children,
        }
    }
}

/// Everything the menu shows besides the snapshot.
pub struct MenuInput<'a> {
    pub snapshot: Option<&'a AccountsSnapshot>,
    pub settings: &'a TraySettings,
    /// `format::health_label`'s `(label, attention)`.
    pub health: (String, bool),
    /// The core `autoswitch.threshold`, for the checked threshold choice.
    pub threshold: f64,
    pub start_at_login: bool,
    /// The background service: `(installed, running)`.
    pub service: (bool, bool),
    /// The dashboard window is shown.
    pub window_visible: bool,
    /// `format::parse_switch_history`'s entries.
    pub history: &'a [String],
    pub now: f64,
    /// A newer release on offer: its version, and whether this copy installs it.
    pub update: Option<(&'a str, bool)>,
}

const NO_ACCOUNTS: &str = "No managed accounts";

/// The whole menu, top to bottom.
pub fn build(input: &MenuInput<'_>) -> Vec<Node> {
    let accounts = input.snapshot.map(|s| s.accounts.as_slice()).unwrap_or(&[]);
    let (health, attention) = &input.health;
    let restart = if input.service.0 {
        Action::ServiceStart
    } else {
        Action::RestartEngine
    };
    let mut menu = vec![if *attention {
        Node::item(health.clone(), restart)
    } else {
        Node::inert(health.clone())
    }];
    menu.push(Node::Separator);
    if accounts.is_empty() {
        menu.push(Node::inert(NO_ACCOUNTS));
    }
    for acc in accounts {
        menu.push(Node::check(
            format::format_account_label(acc, input.now),
            Action::SwitchTo(acc.number.clone()),
            acc.is_active,
        ));
    }
    menu.extend([
        Node::Separator,
        Node::item("Rotate to next", Action::Rotate),
        Node::item("Switch to best", Action::Best),
        Node::item("Next available", Action::NextAvailable),
        Node::Separator,
        Node::submenu(
            "Add account",
            vec![
                Node::item("Sign in to another account…", Action::AddSignIn),
                Node::item("From current login", Action::AddCurrent),
                Node::item("From setup-token…", Action::AddToken),
            ],
        ),
        per_account(accounts, "Disable / enable account", |acc| {
            // A check reads as "held out of rotation".
            Node::check(
                format!("{}  {}", acc.number, account_name(acc)),
                Action::ToggleDisabled(acc.number.clone()),
                acc.disabled,
            )
        }),
        per_account(accounts, "Fallback account", |acc| {
            Node::check(
                format!("{}  {}", acc.number, account_name(acc)),
                Action::ToggleFallback(acc.number.clone()),
                acc.fallback,
            )
        }),
        per_account(accounts, "Remove account", |acc| {
            Node::item(
                format!("{}  {}…", acc.number, account_name(acc)),
                Action::Remove(acc.number.clone()),
            )
        }),
        Node::item("Refresh current credentials", Action::RefreshCredentials),
        history_menu(input.history),
        Node::Separator,
        settings_menu(input),
        if input.window_visible {
            Node::item("Hide dashboard", Action::HideDashboard)
        } else {
            Node::item("Show dashboard", Action::OpenDashboard)
        },
        Node::item("Refresh now", Action::RefreshNow),
        update_item(input.update),
        Node::item("Quit", Action::Quit),
    ]);
    menu
}

/// "Check for updates…", or the update on offer.
pub(crate) fn update_item(update: Option<(&str, bool)>) -> Node {
    match update {
        None => Node::item("Check for updates…", Action::CheckForUpdates),
        Some((version, true)) => Node::item(
            format!("Install cswap {version} and restart"),
            Action::InstallUpdate,
        ),
        Some((version, false)) => Node::item(
            format!("cswap {version} is available…"),
            Action::InstallUpdate,
        ),
    }
}

/// The "Auto-switch accounts" check: the service running when it is
/// installed (it hosts the engine), else the app's own on/off choice.
pub fn auto_switch_checked(s: &TraySettings, service: (bool, bool)) -> bool {
    if service.0 {
        service.1
    } else {
        s.auto_switch_enabled
    }
}

pub(crate) fn per_account(
    accounts: &[cswap_core::models::AccountSnapshot],
    label: &str,
    row: impl Fn(&cswap_core::models::AccountSnapshot) -> Node,
) -> Node {
    let children = if accounts.is_empty() {
        vec![Node::inert(NO_ACCOUNTS)]
    } else {
        accounts.iter().map(row).collect()
    };
    Node::submenu(label, children)
}

fn history_menu(history: &[String]) -> Node {
    let mut children: Vec<Node> = if history.is_empty() {
        vec![Node::inert("No switches logged yet")]
    } else {
        history.iter().map(|h| Node::inert(h.clone())).collect()
    };
    children.push(Node::Separator);
    children.push(Node::item("Open full log…", Action::OpenLog));
    Node::submenu("Switch history", children)
}

fn title_pct_label(mode: &str) -> &'static str {
    match mode {
        "off" => "None",
        "5h" => "Session (5h)",
        "7d" => "Weekly (7d)",
        _ => "Both (5h · 7d)",
    }
}

fn interval_label(secs: u64) -> String {
    if secs.is_multiple_of(60) && secs >= 120 {
        format!("{} minutes", secs / 60)
    } else {
        format!("{secs} seconds")
    }
}

fn settings_menu(input: &MenuInput<'_>) -> Node {
    let s = input.settings;
    let title_pct = TITLE_PCT_CHOICES
        .iter()
        .map(|m| {
            Node::check(
                title_pct_label(m),
                Action::TitlePct((*m).into()),
                s.title_pct == *m,
            )
        })
        .collect();
    let intervals = REFRESH_CHOICES
        .iter()
        .map(|secs| {
            Node::check(
                interval_label(*secs),
                Action::Interval(*secs),
                s.refresh_interval == *secs,
            )
        })
        .collect();
    let thresholds = AUTO_THRESHOLD_CHOICES
        .iter()
        .map(|pct| {
            Node::check(
                format!("{pct}%"),
                Action::Threshold(*pct),
                input.threshold == f64::from(*pct),
            )
        })
        .collect();
    Node::submenu(
        "Settings",
        vec![
            Node::check(
                "Show account name in title",
                Action::ToggleShowName,
                s.show_account_name,
            ),
            Node::submenu("Title percentage", title_pct),
            Node::check(
                "Show reset countdown in title",
                Action::ToggleTitleCountdown,
                s.title_countdown,
            ),
            Node::check(
                "Show model limits in title",
                Action::ToggleTitleScoped,
                s.title_scoped,
            ),
            Node::submenu("Refresh interval", intervals),
            Node::check(
                "Auto-switch accounts",
                Action::ToggleAutoSwitch,
                auto_switch_checked(s, input.service),
            ),
            Node::check(
                "Run auto-switch as a background service",
                Action::ToggleService,
                input.service.0,
            ),
            Node::submenu("Auto-switch threshold", thresholds),
            Node::Separator,
            Node::check(
                "Start at login",
                Action::ToggleStartAtLogin,
                input.start_at_login,
            ),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{account, reading, snapshot};

    const NOW: f64 = 1_800_000_000.0;

    fn labels(nodes: &[Node]) -> Vec<String> {
        nodes
            .iter()
            .map(|n| match n {
                Node::Item { label, .. }
                | Node::Submenu { label, .. }
                | Node::Shortcut { label, .. } => label.clone(),
                Node::Separator => "---".into(),
                Node::Predefined(p) => format!("{p:?}"),
            })
            .collect()
    }

    fn submenu<'a>(nodes: &'a [Node], label: &str) -> &'a [Node] {
        nodes
            .iter()
            .find_map(|n| match n {
                Node::Submenu { label: l, children } if l == label => Some(children.as_slice()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no submenu {label}"))
    }

    fn input<'a>(
        snap: Option<&'a AccountsSnapshot>,
        settings: &'a TraySettings,
        history: &'a [String],
        attention: bool,
    ) -> MenuInput<'a> {
        MenuInput {
            snapshot: snap,
            settings,
            health: ("Auto-switch off · no usage reading yet".into(), attention),
            threshold: 90.0,
            start_at_login: true,
            service: (false, false),
            window_visible: false,
            history,
            now: NOW,
            update: None,
        }
    }

    #[test]
    fn top_level_layout() {
        let mut fb = account("2", "b@x.io", reading(1.0, 2.0, NOW));
        fb.fallback = true;
        let snap = snapshot(
            vec![account("1", "a@x.io", reading(10.0, 20.0, NOW)), fb],
            Some("1"),
        );
        let s = TraySettings::default();
        let menu = build(&input(Some(&snap), &s, &[], false));
        let l = labels(&menu);
        assert_eq!(l[0], "Auto-switch off · no usage reading yet");
        assert!(l[2].starts_with("1  a@x.io  5h 10%"));
        assert!(l[3].starts_with("2  b@x.io  (fallback)"));
        assert_eq!(
            &l[4..],
            [
                "---",
                "Rotate to next",
                "Switch to best",
                "Next available",
                "---",
                "Add account",
                "Disable / enable account",
                "Fallback account",
                "Remove account",
                "Refresh current credentials",
                "Switch history",
                "---",
                "Settings",
                "Show dashboard",
                "Refresh now",
                "Check for updates…",
                "Quit",
            ]
        );
        // The active account is checked, the health row inert.
        assert!(
            matches!(&menu[2], Node::Item { checked: Some(true), action: Some(Action::SwitchTo(n)), .. } if n == "1")
        );
        assert!(matches!(
            &menu[3],
            Node::Item {
                checked: Some(false),
                ..
            }
        ));
        assert!(matches!(&menu[0], Node::Item { action: None, .. }));
    }

    #[test]
    fn health_row_restarts_when_it_needs_attention() {
        let s = TraySettings::default();
        let menu = build(&input(None, &s, &[], true));
        assert!(matches!(
            &menu[0],
            Node::Item {
                action: Some(Action::RestartEngine),
                ..
            }
        ));
        assert_eq!(labels(&menu)[2], NO_ACCOUNTS);
        assert_eq!(labels(submenu(&menu, "Remove account")), [NO_ACCOUNTS]);
    }

    #[test]
    fn the_service_host_changes_the_health_click_and_the_checks() {
        let s = TraySettings::default();
        let mut inp = input(None, &s, &[], true);
        inp.service = (true, false);
        inp.window_visible = true;
        let menu = build(&inp);
        assert!(matches!(
            &menu[0],
            Node::Item {
                action: Some(Action::ServiceStart),
                ..
            }
        ));
        assert!(labels(&menu).contains(&"Hide dashboard".to_string()));
        let settings = submenu(&menu, "Settings");
        let check = |label: &str| {
            settings.iter().find_map(|n| match n {
                Node::Item {
                    label: l, checked, ..
                } if l == label => *checked,
                _ => None,
            })
        };
        assert_eq!(check("Run auto-switch as a background service"), Some(true));
        assert_eq!(check("Auto-switch accounts"), Some(false));
        inp.service = (true, true);
        let menu = build(&inp);
        let settings = submenu(&menu, "Settings");
        assert!(settings.iter().any(|n| matches!(n, Node::Item { label, checked: Some(true), .. } if label == "Auto-switch accounts")));
    }

    #[test]
    fn new_action_ids_round_trip() {
        for a in [
            Action::HideDashboard,
            Action::ToggleService,
            Action::ServiceInstall,
            Action::ServiceUninstall,
            Action::ServiceStart,
            Action::ServiceStop,
            Action::ServiceRestart,
            Action::Navigate("auto".into()),
            Action::Strategy("weekly-first".into()),
            Action::RunCheckNow,
            Action::OpenSettings,
            Action::OpenDocs,
            Action::Minimize,
            Action::BringToFront,
            Action::CheckForUpdates,
            Action::InstallUpdate,
        ] {
            assert_eq!(Action::parse(&a.id()), Some(a));
        }
    }

    #[test]
    fn the_update_row_offers_what_this_copy_can_do() {
        let s = TraySettings::default();
        let mut inp = input(None, &s, &[], false);
        inp.update = Some(("0.1.2", true));
        let menu = build(&inp);
        let n = menu.len();
        assert_eq!(
            menu[n - 2],
            Node::item("Install cswap 0.1.2 and restart", Action::InstallUpdate)
        );
        assert_eq!(
            update_item(Some(("0.1.2", false))),
            Node::item("cswap 0.1.2 is available…", Action::InstallUpdate)
        );
    }

    #[test]
    fn toggle_submenus_check_current_state() {
        let mut a = account("1", "a@x.io", reading(1.0, 1.0, NOW));
        a.disabled = true;
        a.alias = "work".into();
        let mut b = account("2", "b@x.io", reading(1.0, 1.0, NOW));
        b.fallback = true;
        let snap = snapshot(vec![a, b], Some("2"));
        let s = TraySettings::default();
        let menu = build(&input(Some(&snap), &s, &[], false));
        let disable = submenu(&menu, "Disable / enable account");
        assert_eq!(labels(disable), ["1  work  (a@x.io)", "2  b@x.io"]);
        assert!(
            matches!(&disable[0], Node::Item { checked: Some(true), action: Some(Action::ToggleDisabled(n)), .. } if n == "1")
        );
        let fallback = submenu(&menu, "Fallback account");
        assert!(matches!(
            &fallback[0],
            Node::Item {
                checked: Some(false),
                ..
            }
        ));
        assert!(
            matches!(&fallback[1], Node::Item { checked: Some(true), action: Some(Action::ToggleFallback(n)), .. } if n == "2")
        );
        let remove = submenu(&menu, "Remove account");
        assert!(
            matches!(&remove[1], Node::Item { action: Some(Action::Remove(n)), .. } if n == "2")
        );
    }

    #[test]
    fn history_and_settings_submenus() {
        let s = TraySettings {
            title_pct: "7d".into(),
            refresh_interval: 300,
            ..TraySettings::default()
        };
        let history = vec!["3 → 1   2026-06-27 02:06".to_owned()];
        let menu = build(&input(None, &s, &history, false));
        assert_eq!(
            labels(submenu(&menu, "Switch history")),
            ["3 → 1   2026-06-27 02:06", "---", "Open full log…"]
        );
        let settings = submenu(&menu, "Settings");
        let pct = submenu(settings, "Title percentage");
        assert!(
            matches!(&pct[2], Node::Item { label, checked: Some(true), .. } if label == "Weekly (7d)")
        );
        let interval = submenu(settings, "Refresh interval");
        assert_eq!(labels(interval), ["30 seconds", "60 seconds", "5 minutes"]);
        assert!(matches!(
            &interval[2],
            Node::Item {
                checked: Some(true),
                ..
            }
        ));
        let thresholds = submenu(settings, "Auto-switch threshold");
        assert_eq!(labels(thresholds), ["80%", "90%", "95%", "98%"]);
        assert!(matches!(
            &thresholds[1],
            Node::Item {
                checked: Some(true),
                ..
            }
        ));
        assert!(matches!(
            settings.last(),
            Some(Node::Item {
                checked: Some(true),
                action: Some(Action::ToggleStartAtLogin),
                ..
            })
        ));
        let empty = build(&input(None, &s, &[], false));
        assert_eq!(
            labels(submenu(&empty, "Switch history"))[0],
            "No switches logged yet"
        );
    }

    #[test]
    fn action_ids_round_trip() {
        let all = [
            Action::RestartEngine,
            Action::SwitchTo("3".into()),
            Action::Rotate,
            Action::Best,
            Action::NextAvailable,
            Action::AddSignIn,
            Action::AddCurrent,
            Action::AddToken,
            Action::ToggleDisabled("1".into()),
            Action::ToggleFallback("2".into()),
            Action::Remove("4".into()),
            Action::RefreshCredentials,
            Action::OpenLog,
            Action::ToggleShowName,
            Action::TitlePct("both".into()),
            Action::ToggleTitleScoped,
            Action::ToggleTitleCountdown,
            Action::Interval(30),
            Action::ToggleAutoSwitch,
            Action::Threshold(95),
            Action::ToggleStartAtLogin,
            Action::OpenDashboard,
            Action::RefreshNow,
            Action::Quit,
        ];
        for a in all {
            assert_eq!(Action::parse(&a.id()), Some(a));
        }
        assert_eq!(Action::parse("interval:soon"), None);
        assert_eq!(Action::parse("rotate:1"), None);
        assert_eq!(Action::parse("nope"), None);
    }
}
