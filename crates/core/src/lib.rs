//! Core of cswap: the account store, switching, usage and the auto-switch engine.
//!
//! Every function that touches the machine takes an [`Env`] instead of reading
//! process state, so tests run against a sandboxed home, an in-memory Keychain
//! and a fake clock without mutating globals. See `docs/reference/architecture.md`.

pub mod autoswitch;
pub mod cache;
pub mod claude_locks;
pub mod clock;
pub mod credentials;
#[cfg(feature = "demo")]
pub mod demo;
pub mod env;
pub mod error;
pub mod fsutil;
pub mod http;
pub mod json_output;
pub mod keychain;
pub mod lines;
pub mod locking;
pub mod macos_keychain;
pub mod mappings;
pub mod migrations;
pub mod models;
pub mod oauth;
pub mod pace;
pub mod paths;
pub mod poll_policy;
pub mod printer;
pub mod process_detection;
pub mod pyjson;
pub mod service;
pub mod session;
pub mod settings;
pub mod signin;
pub mod snapshot_source;
pub mod spawn;
pub mod subscription;
pub mod switch_history;
pub mod switcher;
#[cfg(test)]
pub(crate) mod testlog;
pub mod transfer;
pub mod update_check;
pub mod usage_store;

pub use env::{Env, NetworkPolicy, Platform};
pub use error::{Error, Result};
