//! The process environment as a value: home, environment variables, platform,
//! Keychain and clock.
//!
//! Core code reads all of these through an [`Env`] and never from process
//! globals, so tests can run in parallel against isolated homes. A test `Env`
//! built by [`Env::sandbox`] is also a guard: writes outside its root are
//! refused ([`Env::check_write`]), its Keychain is in memory, its clock is fake
//! and its network policy allows loopback only. These replace the Python
//! suite's autouse fixtures (`_isolate_real_home`, `block_real_keychain`, the
//! real-store write audit and the loopback network guard).

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use crate::clock::{Clock, FakeClock, SystemClock};
use crate::keychain::{Keychain, MemoryKeychain};
use crate::macos_keychain::SecurityKeychain;
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    MacOs,
    Linux,
    Wsl,
    Windows,
    Unknown,
}

impl Platform {
    /// The platform this binary runs on. WSL is Linux with `WSL_DISTRO_NAME` set.
    pub fn detect(vars: &BTreeMap<OsString, OsString>) -> Self {
        if cfg!(target_os = "macos") {
            Platform::MacOs
        } else if cfg!(target_os = "windows") {
            Platform::Windows
        } else if cfg!(target_os = "linux") {
            if vars.contains_key(OsStr::new("WSL_DISTRO_NAME")) {
                Platform::Wsl
            } else {
                Platform::Linux
            }
        } else {
            Platform::Unknown
        }
    }

    /// The name used in exports' `exportedFrom`.
    pub fn as_str(self) -> &'static str {
        match self {
            Platform::MacOs => "macos",
            Platform::Linux => "linux",
            Platform::Wsl => "wsl",
            Platform::Windows => "windows",
            Platform::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkPolicy {
    Any,
    /// Only loopback addresses: the fake servers tests start.
    LoopbackOnly,
}

#[derive(Clone)]
pub struct Env {
    pub home: PathBuf,
    pub platform: Platform,
    pub network: NetworkPolicy,
    pub keychain: Arc<dyn Keychain>,
    pub clock: Arc<dyn Clock>,
    vars: BTreeMap<OsString, OsString>,
    sandbox: Option<PathBuf>,
}

impl std::fmt::Debug for Env {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Env")
            .field("home", &self.home)
            .field("platform", &self.platform)
            .field("network", &self.network)
            .field("sandbox", &self.sandbox)
            .finish_non_exhaustive()
    }
}

impl Env {
    /// The real environment of this process.
    ///
    /// On macOS the Keychain is the login Keychain through `/usr/bin/security`
    /// ([`SecurityKeychain`]). Elsewhere it is an empty in-memory stand-in:
    /// the credential store never routes to a Keychain off macOS, so nothing
    /// is ever stored there.
    pub fn from_process() -> Self {
        let vars: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
        let platform = Platform::detect(&vars);
        let keychain: Arc<dyn Keychain> = if platform == Platform::MacOs {
            Arc::new(SecurityKeychain::default())
        } else {
            Arc::new(MemoryKeychain::new())
        };
        Env {
            home: std::env::home_dir().unwrap_or_else(|| PathBuf::from(".")),
            platform,
            network: NetworkPolicy::Any,
            keychain,
            clock: Arc::new(SystemClock),
            vars,
            sandbox: None,
        }
    }

    /// An isolated environment rooted at `root` (normally a temp dir): home is
    /// `root/home`, no environment variables, an in-memory Keychain, a fake
    /// clock, loopback-only network, and writes confined to `root`.
    pub fn sandbox(root: &Path, platform: Platform) -> Self {
        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("create sandbox home");
        Env {
            home,
            platform,
            network: NetworkPolicy::LoopbackOnly,
            keychain: Arc::new(MemoryKeychain::new()),
            clock: Arc::new(FakeClock::new()),
            vars: BTreeMap::new(),
            sandbox: Some(normalize(root)),
        }
    }

    pub fn with_var(mut self, name: &str, value: impl Into<OsString>) -> Self {
        self.vars.insert(name.into(), value.into());
        self
    }

    pub fn without_var(mut self, name: &str) -> Self {
        self.vars.remove(OsStr::new(name));
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_keychain(mut self, keychain: Arc<dyn Keychain>) -> Self {
        self.keychain = keychain;
        self
    }

    /// The variable's value, `None` when unset. An empty value is `Some("")`.
    pub fn var(&self, name: &str) -> Option<&OsStr> {
        self.vars.get(OsStr::new(name)).map(OsString::as_os_str)
    }

    /// The variable's value when set and non-empty.
    pub fn var_nonempty(&self, name: &str) -> Option<&OsStr> {
        self.var(name).filter(|v| !v.is_empty())
    }

    /// All variables, for building a child process's environment.
    pub fn vars(&self) -> &BTreeMap<OsString, OsString> {
        &self.vars
    }

    pub fn is_sandboxed(&self) -> bool {
        self.sandbox.is_some()
    }

    /// Refuse a write outside the sandbox root. Every write path in the crate
    /// calls this on the final target, after resolving symlinks. A real
    /// environment allows everything.
    pub fn check_write(&self, path: &Path) -> Result<()> {
        match &self.sandbox {
            Some(root) if !normalize(path).starts_with(root) => {
                Err(Error::OutsideSandbox(path.to_path_buf()))
            }
            _ => Ok(()),
        }
    }
}

/// Lexically normalise a path: make it absolute and fold `.` and `..`, without
/// touching the filesystem (the target may not exist yet). The sandbox root
/// longest existing ancestor is canonicalised, so a temp dir under a symlinked
/// `/var` (macOS) compares equal to its resolved form.
fn normalize(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut folded = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                folded.pop();
            }
            other => folded.push(other),
        }
    }
    // Canonicalise the longest existing ancestor, then append the rest.
    let mut existing = folded.as_path();
    let mut rest = Vec::new();
    while !existing.exists() {
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                existing = parent;
            }
            _ => break,
        }
    }
    let mut out = std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());
    for name in rest.into_iter().rev() {
        out.push(name);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_refuses_writes_outside_its_root() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        assert!(
            env.check_write(&env.home.join(".claude/.credentials.json"))
                .is_ok()
        );
        assert!(env.check_write(&tmp.path().join("x/../y")).is_ok());
        assert!(env.check_write(&tmp.path().join("../escaped")).is_err());
        assert!(env.check_write(Path::new("/etc/passwd")).is_err());
    }

    #[test]
    fn real_env_allows_writes_anywhere() {
        let env = Env::from_process();
        assert!(!env.is_sandboxed());
        assert!(env.check_write(Path::new("/anywhere")).is_ok());
    }

    #[test]
    fn var_distinguishes_unset_from_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux).with_var("A", "");
        assert_eq!(env.var("A"), Some(OsStr::new("")));
        assert_eq!(env.var_nonempty("A"), None);
        assert_eq!(env.var("B"), None);
    }
}
