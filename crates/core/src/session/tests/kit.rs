//! Fixtures for the session tests: the Python suite's `seeded_switcher`,
//! `manager`, `auth_status_tracks_seed`, `refresh_rotates`, `capture_exec` and
//! the monkeypatch seams, over the switcher's [`Harness`].
//!
//! `claude` is a shell script on a PATH the sandboxed environment names; what
//! `claude auth status --json` answers is read from a control file in the
//! sandbox, so a test can change it between calls.

#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};

use crate::oauth::RefreshOutcome;
use crate::process_detection::ClaudeSession;
use crate::session::{Launch, SessionManager, session_dir_for};
use crate::switcher::Switcher;
use crate::switcher::testkit::Harness;
use crate::{Env, Platform, Result, pyjson};

pub(crate) const ACCOUNT_EMAIL: &str = "account2@example.com";
pub(crate) const ACCOUNT_NUM: &str = "2";
pub(crate) const ORG_UUID: &str = "org-uuid-2";

pub(crate) fn creds() -> String {
    pyjson::dumps(&json!({"claudeAiOauth": {
        "accessToken": "stored-access", "refreshToken": "stored-refresh", "expiresAt": 1}}))
}

pub(crate) fn rotated_creds() -> String {
    pyjson::dumps(&json!({"claudeAiOauth": {
        "accessToken": "fresh-access", "refreshToken": "rotated-refresh",
        "expiresAt": 9_999_999_999_999_i64}}))
}

pub(crate) fn config() -> String {
    pyjson::dumps(&json!({
        "oauthAccount": {"emailAddress": ACCOUNT_EMAIL, "accountUuid": "uuid-2",
                         "organizationUuid": ORG_UUID},
        "theme": "light",
    }))
}

/// A point where a test makes an operation fail (or watches it).
#[derive(Debug, Clone, Copy)]
pub(crate) enum Point<'a> {
    MakeLink { target: &'a Path, dest: &'a Path },
    MakeDirLink { target: &'a Path, dest: &'a Path },
    RemoveLink { link: &'a Path },
    Replace { src: &'a Path, dst: &'a Path },
    Move { src: &'a Path, dst: &'a Path },
    QuarantineBefore { rel: &'a Path },
    QuarantineAfter { rel: &'a Path },
    ProperLock,
    WriteJson { path: &'a Path },
}

type FaultFn = Arc<dyn Fn(Point<'_>) -> io::Result<()>>;
type ScanFn = Arc<dyn Fn(&Path) -> (Vec<ClaudeSession>, usize)>;
type SetupFn = Arc<dyn Fn(Option<bool>) -> Result<()>>;
type ValidFn = Arc<dyn Fn(&Path) -> Option<bool>>;
type LockFn = Arc<dyn Fn() -> io::Result<bool>>;
type GateFn = Arc<dyn Fn(&Switcher, &str, &str, &str) -> RefreshOutcome>;

/// The seams a [`SessionManager`] offers its tests (Python monkeypatches the
/// functions themselves).
#[derive(Default)]
pub(crate) struct SessionHooks {
    pub warned: RefCell<Vec<String>>,
    pub scan: RefCell<Option<ScanFn>>,
    pub signed_out: Cell<Option<bool>>,
    pub gate: RefCell<Option<GateFn>>,
    pub setup: RefCell<Option<SetupFn>>,
    pub valid: RefCell<Option<ValidFn>>,
    pub can_symlink: Cell<Option<bool>>,
    pub can_junction: Cell<Option<bool>>,
    /// `Ok(true)`: take the lock for real; `Ok(false)`: busy; `Err`: the lock
    /// file cannot be opened.
    pub migration_lock: RefCell<Option<LockFn>>,
    pub lock_held: RefCell<Option<Arc<dyn Fn()>>>,
    pub lock_release: RefCell<Option<Arc<dyn Fn()>>>,
    pub faults: RefCell<Option<FaultFn>>,
}

impl SessionHooks {
    pub(crate) fn fault(&self, at: Point<'_>) -> io::Result<()> {
        let f = self.faults.borrow().clone();
        match f {
            Some(f) => f(at),
            None => Ok(()),
        }
    }
}

pub(crate) fn denied(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{what} (injected)"),
    )
}

/// The fake `claude`, written once per test process (a script written while
/// another test spawns could be inherited open and refuse to exec).
fn fake_claude_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("cswap-fake-claude-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = format!(
            r#"#!/bin/sh
mode=seed
if [ -n "$FAKE_CLAUDE_CTL" ] && [ -f "$FAKE_CLAUDE_CTL" ]; then read -r mode < "$FAKE_CLAUDE_CTL"; fi
if [ -n "$FAKE_CLAUDE_CTL" ]; then printf '%s\n' "$CLAUDE_CONFIG_DIR" >> "$FAKE_CLAUDE_CTL.probes"; fi
case "$mode" in
  seed)
    if [ -f "$CLAUDE_CONFIG_DIR/.credentials.json" ]; then
      printf '%s' '{{"loggedIn": true, "authMethod": "claude.ai", "email": "{ACCOUNT_EMAIL}", "orgId": "{ORG_UUID}"}}'
    else
      printf '%s' '{{"loggedIn": false, "authMethod": "none"}}'
    fi ;;
  invalid) printf '%s' '{{"loggedIn": false, "authMethod": "none"}}' ;;
  payload)
    while IFS= read -r line || [ -n "$line" ]; do printf '%s' "$line"; done < "$FAKE_CLAUDE_CTL.json"
    rc=0
    if [ -f "$FAKE_CLAUDE_CTL.rc" ]; then read -r rc < "$FAKE_CLAUDE_CTL.rc"; fi
    exit "$rc" ;;
  timeout) exec /bin/sleep 5 ;;
esac
"#
        );
        let tmp = dir.join("claude.tmp");
        std::fs::write(&tmp, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // `claude.CMD` too: on a Windows-platform env `which` applies PATHEXT.
        std::fs::copy(&tmp, dir.join("claude.CMD.tmp")).unwrap();
        std::fs::rename(dir.join("claude.CMD.tmp"), dir.join("claude.CMD")).unwrap();
        std::fs::rename(&tmp, dir.join("claude")).unwrap();
        dir
    })
}

/// The `seeded_switcher` home: account 2 fully backed up, `claude` on PATH.
pub(crate) struct S {
    pub h: Harness,
    pub ctl: PathBuf,
    pub launches: Arc<Mutex<Vec<Launch>>>,
}

impl S {
    /// macOS, like the Python fixture (Keychain paths run on any host).
    pub(crate) fn new() -> Self {
        Self::with(Platform::MacOs, |e| e)
    }

    pub(crate) fn on(platform: Platform) -> Self {
        Self::with(platform, |e| e)
    }

    pub(crate) fn with(platform: Platform, edit: impl FnOnce(Env) -> Env) -> Self {
        let mut ctl = PathBuf::new();
        let h = Harness::with_env(platform, |env| {
            ctl = env.home.parent().unwrap().join("fake-claude-mode");
            let path = format!("{}:/usr/bin:/bin", fake_claude_dir().display());
            edit(
                env.with_var("PATH", path)
                    .with_var("USER", "tester")
                    .with_var("FAKE_CLAUDE_CTL", ctl.as_os_str()),
            )
        });
        h.write_sequence(&json!({
            "activeAccountNumber": 1,
            "lastUpdated": "2024-01-01T00:00:00Z",
            "sequence": [1, 2],
            "accounts": {
                "1": {"email": "account1@example.com", "uuid": "uuid-1",
                      "organizationUuid": "org-uuid-1", "organizationName": "Org One",
                      "added": "2024-01-01T00:00:00Z"},
                ACCOUNT_NUM: {"email": ACCOUNT_EMAIL, "uuid": "uuid-2",
                              "organizationUuid": ORG_UUID, "organizationName": "Org Two",
                              "added": "2024-01-02T00:00:00Z"},
            },
        }));
        h.sw.write_account_credentials(ACCOUNT_NUM, ACCOUNT_EMAIL, &creds())
            .unwrap();
        h.sw.write_account_config(ACCOUNT_NUM, ACCOUNT_EMAIL, &config())
            .unwrap();
        S {
            h,
            ctl,
            launches: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub(crate) fn sw(&self) -> &Switcher {
        &self.h.sw
    }

    pub(crate) fn home(&self) -> &Path {
        &self.h.home
    }

    /// `~/.claude`.
    pub(crate) fn source(&self) -> PathBuf {
        self.h.home.join(".claude")
    }

    pub(crate) fn backup(&self) -> &Path {
        &self.h.sw.backup_dir
    }

    pub(crate) fn session_dir(&self) -> PathBuf {
        session_dir_for(&self.h.sw.backup_dir, ACCOUNT_NUM, ACCOUNT_EMAIL)
    }

    /// The `manager` fixture plus the autouse ones: a recording executor
    /// (`capture_exec`), a default login that holds a working token, a
    /// Windows machine without the symlink privilege, short waits.
    pub(crate) fn mgr(&self) -> SessionManager<'_> {
        let launches = self.launches.clone();
        let m = SessionManager::new(&self.h.sw).with_executor(Box::new(move |l: &Launch| {
            launches.lock().unwrap().push(l.clone());
            Ok(0)
        }));
        m.hooks.signed_out.set(Some(false));
        m.hooks.can_symlink.set(Some(false));
        let mut m = m;
        m.timeouts.auth_status = Duration::from_millis(500);
        m.timeouts.migration_lock = Duration::from_millis(200);
        m.timeouts.staged_cleanup = Duration::from_millis(200);
        m.timeouts.mcp_lock = Duration::from_millis(300);
        m.timeouts.bootstrap_lock = Duration::from_secs(2);
        m
    }

    /// The last launch handed to the executor.
    pub(crate) fn launched(&self) -> Launch {
        self.launches
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("nothing launched")
    }

    pub(crate) fn launch_count(&self) -> usize {
        self.launches.lock().unwrap().len()
    }

    /// What `claude auth status --json` answers: `seed` (logged in iff the
    /// profile has `.credentials.json`), `invalid`, `timeout`.
    pub(crate) fn auth(&self, mode: &str) {
        std::fs::write(&self.ctl, format!("{mode}\n")).unwrap();
    }

    /// Answer with `payload` and exit code `rc`.
    pub(crate) fn auth_payload(&self, payload: &Value, rc: i32) {
        self.auth("payload");
        std::fs::write(self.ctl.with_extension("json"), pyjson::dumps(payload)).unwrap();
        std::fs::write(self.ctl.with_extension("rc"), format!("{rc}\n")).unwrap();
    }

    /// The profile dirs every probe pointed at.
    pub(crate) fn probes(&self) -> Vec<String> {
        let mut p = self.ctl.clone().into_os_string();
        p.push(".probes");
        std::fs::read_to_string(p)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    pub(crate) fn stdout(&self) -> String {
        self.h.stdout()
    }

    /// Make account 2 the default login (`_get_current_account`).
    pub(crate) fn make_default_login(&self) {
        std::fs::write(
            self.home().join(".claude.json"),
            pyjson::dumps(&json!({"oauthAccount": {
                "emailAddress": ACCOUNT_EMAIL, "organizationUuid": ORG_UUID}})),
        )
        .unwrap();
    }

    /// `run.shareHistory` as `cswap config set` writes it.
    pub(crate) fn turn_sharing(&self, value: &str) {
        crate::settings::set_setting(&self.h.env, self.backup(), "run.shareHistory", value)
            .unwrap();
    }
}

/// `refresh_rotates`: the gate persists [`rotated_creds`] like the real one
/// and returns it; records the snapshots it was handed.
pub(crate) fn refresh_rotates(m: &SessionManager<'_>) -> Arc<Mutex<Vec<String>>> {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    *m.hooks.gate.borrow_mut() = Some(Arc::new(move |sw, num, email, snapshot| {
        seen.lock().unwrap().push(snapshot.to_owned());
        sw.write_account_credentials(num, email, &rotated_creds())
            .unwrap();
        RefreshOutcome {
            credentials: Some(rotated_creds()),
            ..Default::default()
        }
    }));
    calls
}

/// The gate answers `outcome` and records the snapshots.
pub(crate) fn gate_returns(
    m: &SessionManager<'_>,
    outcome: RefreshOutcome,
) -> Arc<Mutex<Vec<String>>> {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    *m.hooks.gate.borrow_mut() = Some(Arc::new(move |_, _, _, snapshot| {
        seen.lock().unwrap().push(snapshot.to_owned());
        outcome.clone()
    }));
    calls
}

/// Every liveness scan answers `sessions` and `unreadable`.
pub(crate) fn scans(m: &SessionManager<'_>, sessions: Vec<ClaudeSession>, unreadable: usize) {
    *m.hooks.scan.borrow_mut() = Some(Arc::new(move |_| (sessions.clone(), unreadable)));
}

pub(crate) fn blocker(pid: i64, session_id: &str, cwd: &str, started_at: i64) -> ClaudeSession {
    ClaudeSession {
        pid,
        session_id: session_id.into(),
        cwd: cwd.into(),
        started_at,
        kind: "interactive".into(),
        entrypoint: "cli".into(),
        status: None,
    }
}

pub(crate) fn fail_at(m: &SessionManager<'_>, f: impl Fn(Point<'_>) -> io::Result<()> + 'static) {
    *m.hooks.faults.borrow_mut() = Some(Arc::new(f));
}

/// A live claude in `dir` (this process's pid is always alive).
pub(crate) fn make_live(dir: &Path) {
    let pid = std::process::id();
    std::fs::create_dir_all(dir.join("sessions")).unwrap();
    std::fs::write(
        dir.join("sessions").join(format!("{pid}.json")),
        format!("{{\"pid\": {pid}}}"),
    )
    .unwrap();
}

/// The record a running claude leaves in its config dir, with a session id.
pub(crate) fn live_record(config_dir: &Path, session_id: &str) {
    let pid = std::process::id();
    std::fs::create_dir_all(config_dir.join("sessions")).unwrap();
    std::fs::write(
        config_dir.join("sessions").join(format!("{pid}.json")),
        pyjson::dumps(&json!({
            "pid": pid, "sessionId": session_id, "cwd": "/home/user/app",
            "startedAt": 0, "kind": "interactive", "entrypoint": "cli",
        })),
    )
    .unwrap();
}

pub(crate) fn read(p: impl AsRef<Path>) -> String {
    std::fs::read_to_string(p).unwrap()
}

pub(crate) fn write(p: impl AsRef<Path>, text: &str) {
    let p = p.as_ref();
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(p, text).unwrap();
}

pub(crate) fn readlink(p: impl AsRef<Path>) -> PathBuf {
    std::fs::read_link(p).unwrap()
}

pub(crate) fn json_of(p: impl AsRef<Path>) -> Value {
    serde_json::from_str(&read(p)).unwrap()
}

pub(crate) fn manifest_items(session_dir: &Path) -> Vec<String> {
    json_of(session_dir.join(crate::session::SHARE_MANIFEST))["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect()
}

pub(crate) fn symlink(target: impl AsRef<Path>, link: impl AsRef<Path>) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let _ = (target, link);
        unreachable!("symlink tests are unix-only");
    }
}

/// Every file under `root` named `name`, sorted.
pub(crate) fn rglob(root: &Path, name: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    fn walk(dir: &Path, name: &str, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() && !p.is_symlink() {
                walk(&p, name, out);
            } else if p.file_name().is_some_and(|n| n == name) {
                out.push(p);
            }
        }
    }
    walk(root, name, &mut out);
    out.sort();
    out
}
