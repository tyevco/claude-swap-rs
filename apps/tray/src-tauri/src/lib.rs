//! cswap's tray app and dashboard: a thin Tauri shell over `cswap-core`.
//!
//! Replaces the Python version's macOS menu bar (`menubar.py`, with its
//! launch agent and app bundle) and its Textual TUI, on macOS, Windows and
//! Linux. All account logic stays in `cswap-core`; this crate formats what it
//! reports and hosts its auto-switch engine.
//!
//! | Module | Holds |
//! |---|---|
//! | [`settings`] | `tray_settings.json`, migrated once from the menu bar's file |
//! | [`format`] | title, account rows, health row, switch history (pure) |
//! | [`menu_model`] | the tray menu as data, and its click actions (pure) |
//! | [`app_menu`] | the dashboard's application menu bar as data (pure) |
//! | [`view`] | the dashboard's snapshot shape: lines, pace, ranked candidates (pure) |
//! | [`engine`] | hosting the core engine on a thread; notifications from its events |
//! | [`launch`] | launch arguments (`--dashboard`, `--watch`, `--auto`) and the `cswap login` terminal |
//! | [`update`] | self-update from GitHub releases: when to check, what to show, the service after |
//! | [`state`] | the state over one `Switcher`, every account operation, and the background service's hosting (blocking) |
//! | `app` | the Tauri wiring: tray, worker threads, commands |
//!
//! Threads: the UI thread only renders. A refresh thread takes snapshots on the
//! user's interval (or on request), a sync thread drains engine events and
//! watches for switches made elsewhere once a second, the engine runs on its
//! own thread, and every command runs on `spawn_blocking`.

pub mod app_menu;
pub mod engine;
pub mod format;
pub mod launch;
pub mod menu_model;
pub mod settings;
pub mod state;
pub mod update;
pub mod view;

mod app;
#[cfg(feature = "demo")]
mod demo;
#[cfg(test)]
mod testkit;

pub use app::run;
