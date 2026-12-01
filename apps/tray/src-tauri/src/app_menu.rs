//! The dashboard's application menu as data: the menu bar a desktop app has
//! (macOS's top bar while the dashboard is shown, the window's menu bar on
//! Windows and Linux). Built from the same snapshot and settings as the tray
//! menu, with the same [`Action`]s, and rendered by `app.rs`; rebuilt when
//! anything it shows changes.
//!
//! macOS gets the app menu (About, Settings…, Hide, Hide Others, Show All,
//! Quit). Windows and Linux have no app menu, so Settings… and Quit go in a
//! File menu there.

use cswap_core::models::AccountsSnapshot;

use crate::format::account_name;
use crate::menu_model::{Action, Node, Predefined, auto_switch_checked, per_account, update_item};
use crate::settings::TraySettings;

/// The repository whose docs Help opens.
pub const DOCS_URL: &str = "https://github.com/tyevco/claude-swap-rs";

/// The views and their shortcuts, in tab order.
pub const VIEWS: [(&str, &str, &str); 5] = [
    ("overview", "Overview", "CmdOrCtrl+1"),
    ("switch", "Switch", "CmdOrCtrl+2"),
    ("watch", "Watch", "CmdOrCtrl+3"),
    ("auto", "Auto", "CmdOrCtrl+4"),
    ("settings", "Settings", "CmdOrCtrl+5"),
];

/// The background service as the menu shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceMenu {
    pub installed: bool,
    pub running: bool,
    pub pid: Option<u32>,
}

/// Everything the application menu shows.
pub struct AppMenuInput<'a> {
    pub snapshot: Option<&'a AccountsSnapshot>,
    pub settings: &'a TraySettings,
    /// The core `autoswitch.strategy`.
    pub strategy: &'a str,
    pub strategies: &'a [&'a str],
    pub service: ServiceMenu,
    /// Build the macOS app menu (else a File menu).
    pub macos: bool,
    /// A newer release on offer: its version, and whether this copy installs it.
    pub update: Option<(&'a str, bool)>,
}

/// The menu bar: one submenu per top-level menu.
pub fn build(input: &AppMenuInput<'_>) -> Vec<Node> {
    let mut menus = Vec::new();
    if input.macos {
        menus.push(Node::submenu(
            "cswap",
            vec![
                Node::Predefined(Predefined::About),
                update_item(input.update),
                Node::shortcut("Settings…", Action::OpenSettings, "CmdOrCtrl+,"),
                Node::Separator,
                Node::Predefined(Predefined::Hide),
                Node::Predefined(Predefined::HideOthers),
                Node::Predefined(Predefined::ShowAll),
                Node::Separator,
                Node::shortcut("Quit cswap", Action::Quit, "CmdOrCtrl+Q"),
            ],
        ));
    } else {
        menus.push(Node::submenu(
            "File",
            vec![
                Node::shortcut("Settings…", Action::OpenSettings, "CmdOrCtrl+,"),
                Node::Separator,
                Node::shortcut("Quit", Action::Quit, "CmdOrCtrl+Q"),
            ],
        ));
    }
    menus.push(Node::submenu(
        "Edit",
        vec![
            Node::Predefined(Predefined::Undo),
            Node::Predefined(Predefined::Redo),
            Node::Separator,
            Node::Predefined(Predefined::Cut),
            Node::Predefined(Predefined::Copy),
            Node::Predefined(Predefined::Paste),
            Node::Predefined(Predefined::SelectAll),
        ],
    ));
    menus.push(accounts_menu(input));
    menus.push(auto_menu(input));
    menus.push(Node::submenu(
        "View",
        VIEWS
            .iter()
            .map(|(id, label, accel)| Node::shortcut(*label, Action::Navigate((*id).into()), accel))
            .collect(),
    ));
    menus.push(Node::submenu(
        "Window",
        vec![
            Node::shortcut("Minimize", Action::Minimize, "CmdOrCtrl+M"),
            Node::shortcut("Hide dashboard", Action::HideDashboard, "CmdOrCtrl+W"),
            Node::Separator,
            Node::item("Bring All to Front", Action::BringToFront),
        ],
    ));
    let mut help = vec![
        Node::item("cswap documentation", Action::OpenDocs),
        Node::item("Open log file", Action::OpenLog),
    ];
    // macOS keeps it in the app menu, where Mac apps put it.
    if !input.macos {
        help.extend([Node::Separator, update_item(input.update)]);
    }
    menus.push(Node::submenu("Help", help));
    menus
}

fn accounts_menu(input: &AppMenuInput<'_>) -> Node {
    let accounts = input.snapshot.map(|s| s.accounts.as_slice()).unwrap_or(&[]);
    let name = |acc: &cswap_core::models::AccountSnapshot| {
        format!("{}  {}", acc.number, account_name(acc))
    };
    let switch_to = per_account(accounts, "Switch to", |acc| {
        let mut label = name(acc);
        if acc.disabled {
            label.push_str("  (disabled)");
        }
        if acc.fallback {
            label.push_str("  (fallback)");
        }
        Node::check(label, Action::SwitchTo(acc.number.clone()), acc.is_active)
    });
    Node::submenu(
        "Accounts",
        vec![
            switch_to,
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
            per_account(accounts, "Fallback", |acc| {
                Node::check(
                    name(acc),
                    Action::ToggleFallback(acc.number.clone()),
                    acc.fallback,
                )
            }),
            per_account(accounts, "Disable / enable", |acc| {
                Node::check(
                    name(acc),
                    Action::ToggleDisabled(acc.number.clone()),
                    acc.disabled,
                )
            }),
            per_account(accounts, "Remove…", |acc| {
                Node::item(
                    format!("{}…", name(acc)),
                    Action::Remove(acc.number.clone()),
                )
            }),
            Node::Separator,
            Node::shortcut("Refresh now", Action::RefreshNow, "CmdOrCtrl+R"),
        ],
    )
}

fn auto_menu(input: &AppMenuInput<'_>) -> Node {
    let svc = &input.service;
    let strategies = input
        .strategies
        .iter()
        .map(|s| Node::check(*s, Action::Strategy((*s).into()), input.strategy == *s))
        .collect();
    let status = match (svc.installed, svc.running, svc.pid) {
        (false, _, _) => "Not installed".to_string(),
        (true, true, Some(pid)) => format!("Running (pid {pid})"),
        (true, true, None) => "Running".into(),
        (true, false, _) => "Stopped".into(),
    };
    let when = |on: bool, label: &str, action: Action| {
        if on {
            Node::item(label, action)
        } else {
            Node::inert(label)
        }
    };
    let service = vec![
        Node::inert(status),
        Node::Separator,
        Node::item(
            if svc.installed {
                "Reinstall"
            } else {
                "Install"
            },
            Action::ServiceInstall,
        ),
        when(svc.installed, "Uninstall", Action::ServiceUninstall),
        when(svc.installed && !svc.running, "Start", Action::ServiceStart),
        when(svc.running, "Stop", Action::ServiceStop),
        when(svc.installed, "Restart", Action::ServiceRestart),
    ];
    Node::submenu(
        "Auto-switch",
        vec![
            Node::check(
                "Enabled",
                Action::ToggleAutoSwitch,
                auto_switch_checked(input.settings, (svc.installed, svc.running)),
            ),
            Node::submenu("Strategy", strategies),
            Node::item("Run one check now", Action::RunCheckNow),
            Node::Separator,
            Node::submenu("Background service", service),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{account, reading, snapshot};

    const NOW: f64 = 1_800_000_000.0;
    const STRATEGIES: [&str; 4] = [
        "best",
        "weekly-first",
        "consume-first",
        "priority-consume-first",
    ];

    fn label(n: &Node) -> String {
        match n {
            Node::Item { label, .. }
            | Node::Submenu { label, .. }
            | Node::Shortcut { label, .. } => label.clone(),
            Node::Separator => "---".into(),
            Node::Predefined(p) => format!("{p:?}"),
        }
    }

    fn sub<'a>(nodes: &'a [Node], name: &str) -> &'a [Node] {
        nodes
            .iter()
            .find_map(|n| match n {
                Node::Submenu { label, children } if label == name => Some(children.as_slice()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no submenu {name}"))
    }

    fn labels(nodes: &[Node]) -> Vec<String> {
        nodes.iter().map(label).collect()
    }

    fn menu(macos: bool, service: ServiceMenu) -> Vec<Node> {
        let mut fb = account("2", "b@x.io", reading(1.0, 2.0, NOW));
        fb.fallback = true;
        let mut off = account("3", "c@x.io", reading(1.0, 2.0, NOW));
        off.disabled = true;
        let snap = snapshot(
            vec![account("1", "a@x.io", reading(10.0, 20.0, NOW)), fb, off],
            Some("1"),
        );
        let s = TraySettings::default();
        build(&AppMenuInput {
            snapshot: Some(&snap),
            settings: &s,
            strategy: "weekly-first",
            strategies: &STRATEGIES,
            service,
            macos,
            update: None,
        })
    }

    #[test]
    fn top_level_menus_per_platform() {
        let mac = menu(true, ServiceMenu::default());
        assert_eq!(
            labels(&mac),
            [
                "cswap",
                "Edit",
                "Accounts",
                "Auto-switch",
                "View",
                "Window",
                "Help"
            ]
        );
        assert_eq!(
            labels(sub(&mac, "cswap")),
            [
                "About",
                "Check for updates…",
                "Settings…",
                "---",
                "Hide",
                "HideOthers",
                "ShowAll",
                "---",
                "Quit cswap"
            ]
        );
        let other = menu(false, ServiceMenu::default());
        assert_eq!(labels(&other)[0], "File");
        assert_eq!(labels(sub(&other, "File")), ["Settings…", "---", "Quit"]);
        assert_eq!(
            labels(sub(&other, "Edit")),
            ["Undo", "Redo", "---", "Cut", "Copy", "Paste", "SelectAll"]
        );
    }

    #[test]
    fn accounts_menu_marks_active_disabled_and_fallback() {
        let m = menu(true, ServiceMenu::default());
        let accounts = sub(&m, "Accounts");
        let switch_to = sub(accounts, "Switch to");
        assert_eq!(
            labels(switch_to),
            [
                "1  a@x.io",
                "2  b@x.io  (fallback)",
                "3  c@x.io  (disabled)"
            ]
        );
        assert!(
            matches!(&switch_to[0], Node::Item { checked: Some(true), action: Some(Action::SwitchTo(n)), .. } if n == "1")
        );
        assert!(matches!(
            &sub(accounts, "Fallback")[1],
            Node::Item {
                checked: Some(true),
                ..
            }
        ));
        assert!(matches!(
            &sub(accounts, "Disable / enable")[2],
            Node::Item {
                checked: Some(true),
                ..
            }
        ));
        assert!(accounts.contains(&Node::Shortcut {
            label: "Refresh now".into(),
            action: Action::RefreshNow,
            accel: "CmdOrCtrl+R"
        }));
    }

    #[test]
    fn auto_menu_strategy_and_service_rows() {
        let m = menu(true, ServiceMenu::default());
        let auto = sub(&m, "Auto-switch");
        let strategy = sub(auto, "Strategy");
        assert_eq!(labels(strategy), STRATEGIES);
        assert!(matches!(
            &strategy[1],
            Node::Item {
                checked: Some(true),
                ..
            }
        ));
        let svc = sub(auto, "Background service");
        assert_eq!(labels(svc)[0], "Not installed");
        assert!(matches!(
            &svc[2],
            Node::Item {
                action: Some(Action::ServiceInstall),
                ..
            }
        ));
        assert!(
            matches!(&svc[3], Node::Item { action: None, .. }),
            "uninstall inert"
        );

        let m = menu(
            true,
            ServiceMenu {
                installed: true,
                running: true,
                pid: Some(9),
            },
        );
        let auto = sub(&m, "Auto-switch");
        assert!(
            matches!(
                &auto[0],
                Node::Item {
                    checked: Some(true),
                    ..
                }
            ),
            "service running = enabled"
        );
        let svc = sub(auto, "Background service");
        assert_eq!(
            labels(svc),
            [
                "Running (pid 9)",
                "---",
                "Reinstall",
                "Uninstall",
                "Start",
                "Stop",
                "Restart"
            ]
        );
        assert!(
            matches!(&svc[4], Node::Item { action: None, .. }),
            "start inert while running"
        );
        assert!(matches!(
            &svc[5],
            Node::Item {
                action: Some(Action::ServiceStop),
                ..
            }
        ));
    }

    #[test]
    fn view_and_window_shortcuts() {
        let m = menu(false, ServiceMenu::default());
        let view = sub(&m, "View");
        assert_eq!(
            view[3],
            Node::Shortcut {
                label: "Auto".into(),
                action: Action::Navigate("auto".into()),
                accel: "CmdOrCtrl+4"
            }
        );
        let window = sub(&m, "Window");
        assert!(window.contains(&Node::Shortcut {
            label: "Hide dashboard".into(),
            action: Action::HideDashboard,
            accel: "CmdOrCtrl+W"
        }));
        assert_eq!(
            labels(sub(&m, "Help")),
            [
                "cswap documentation",
                "Open log file",
                "---",
                "Check for updates…"
            ]
        );
        let mac = menu(true, ServiceMenu::default());
        assert_eq!(
            labels(sub(&mac, "Help")),
            ["cswap documentation", "Open log file"]
        );
    }
}
