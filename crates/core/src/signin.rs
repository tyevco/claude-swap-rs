//! Sign in to an account through Claude Code, in a scratch profile. Ports
//! `signin.py` (with `session.read_config_dir_credentials`,
//! `session.delete_macos_keychain_entry` and `oauth.extract_oauth_data`, as
//! private helpers).
//!
//! `cswap login` adds or renews an account without touching the login Claude
//! Code is using. cswap does not speak OAuth for this: it runs the installed
//! `claude auth login` with `CLAUDE_CONFIG_DIR` pointing at a scratch
//! directory, the person finishes the sign-in in Claude Code's own prompt, and
//! this module reads back what Claude Code stored there and removes the
//! directory. Which slot the login belongs in is the switcher's decision.
//!
//! What the scratch directory does and does not isolate, read from the Claude
//! Code 2.1.332 binary:
//!
//! - The config file (`<dir>/.claude.json`), the plaintext credential file
//!   (`<dir>/.credentials.json`) and, on macOS, the Keychain item
//!   (`Claude Code-credentials-<hash of the directory>`) follow
//!   `CLAUDE_CONFIG_DIR`. Session mode relies on the same thing.
//! - `CLAUDE_SECURESTORAGE_CONFIG_DIR`, when defined, replaces the directory
//!   for the credential store alone, and Claude Code exports it to the shells
//!   it starts. Left in place it would send the new login to the live store,
//!   so it is removed from the child's environment.
//! - The sign-in's logout step deletes a credential Claude Code created in the
//!   Anthropic profile store (`ANTHROPIC_CONFIG_DIR`, else
//!   `$XDG_CONFIG_HOME/anthropic`, else `~/.config/anthropic`), which the
//!   config directory does not move. That variable is pointed into the
//!   scratch directory.
//! - `claude auth login` does not revoke the login it replaces; `claude auth
//!   logout` and `/logout` do. Cleanup therefore deletes the directory and its
//!   Keychain item and never logs out, which would revoke the login just read.
//! - With `CLAUDE_CODE_OAUTH_REFRESH_TOKEN` set, `claude auth login` spends
//!   that token instead of opening the browser. It is removed, together with
//!   the variables that bypass account sign-in altogether.
//! - On Windows, `CLAUDE_CODE_FORCE_WINDOWS_CREDMAN=1` stores the login in the
//!   Credential Manager instead of `.credentials.json`, which is where it is
//!   read back from. It is removed; the cached feature flag that turns the
//!   same storage on lives in the config file, and a new directory has none.
//!
//! `claude auth login` prints a link, opens the browser and accepts the code
//! pasted back, so the child inherits the terminal. It runs from inside the
//! scratch directory so that no project settings apply. Its exit status is not
//! proof of a stored login: the credential is read back, and a missing one is
//! an error.
//!
//! The browser is not opened unless the caller asks for it. A browser that
//! already holds a claude.ai session completes the sign-in as that account
//! without asking, and `--email` does not change which account that is
//! (observed with Claude Code 2.1.332 and Safari, 2026-11-29), so opening it
//! unasked returns the wrong account whenever another one was wanted. The
//! person opens the printed link where the right account can sign in, a
//! private window for instance, and pastes back the code the page shows.
//! Claude Code 2.1.332 starts the browser with the `browser` setting, else
//! `$BROWSER`, else `open`, and reads `BROWSER=true` as there being no
//! browser; that value is what keeps it from opening one. Only the macOS build
//! was read for this.
//!
//! One sign-in runs at a time. The scratch directory has a fixed path, which
//! fixes the name of its Keychain item, so a run that died half-way is cleaned
//! up by the next one. A sign-in does not start until both are gone: the
//! read-back takes the Keychain item before the credential file, so an item
//! left by an earlier sign-in could be returned as this one's login.
//!
//! Ctrl-C at Claude Code's prompt reaches the whole foreground process group.
//! A child that ends by SIGINT is reported as a cancellation (`Ok(None)`);
//! keeping cswap itself alive through that signal, so the cleanup runs, is the
//! caller's job. A run killed before its cleanup is cleaned up by the next one.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::credentials::services::{keychain_service_name, keychain_services};
use crate::locking::FileLock;
use crate::macos_keychain::keychain_account_name;
use crate::{Env, Error, Platform, Result, pyjson};

pub const SCRATCH_DIR_NAME: &str = "signin";
pub const LOCK_FILE_NAME: &str = ".signin.lock";

/// Variables that replace account sign-in altogether (`session.AUTH_OVERRIDE_ENV_VARS`).
pub const AUTH_OVERRIDE_ENV_VARS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
];

/// Removed from the child's environment on top of [`AUTH_OVERRIDE_ENV_VARS`];
/// the module doc says why for each.
const SIGN_IN_ENV_DROPPED: &[&str] = &[
    "CLAUDE_SECURESTORAGE_CONFIG_DIR",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_OAUTH_SCOPES",
    "CLAUDE_CODE_FORCE_WINDOWS_CREDMAN",
];

/// A capture must not take a stale credential for a locked Keychain's: an
/// unreadable item is read twice, this far apart, before the read fails.
const STRICT_KEYCHAIN_ATTEMPTS: u32 = 2;
const STRICT_KEYCHAIN_RETRY_DELAY: Duration = Duration::from_millis(300);

/// What Claude Code stored for one completed sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignIn {
    pub email: String,
    pub organization_uuid: String,
    pub organization_name: String,
    pub account_uuid: String,
    /// The credential JSON exactly as Claude Code wrote it.
    pub credentials: String,
    /// `{"oauthAccount": ...}` as JSON: the part of `.claude.json` a slot
    /// keeps and a switch splices back.
    pub config: String,
}

/// What [`run`] passes on to `claude auth login`.
#[derive(Debug, Clone, Default)]
pub struct SignInOptions {
    /// Pre-fills the address on the sign-in page; the account that comes back
    /// is whatever the browser signs in.
    pub email: Option<String>,
    pub sso: bool,
    /// Let Claude Code open the sign-in link itself. Without it the person
    /// opens the printed link.
    pub open_browser: bool,
}

/// The directory a sign-in runs in. It exists only while one is running.
pub fn scratch_dir(backup_dir: &Path) -> PathBuf {
    backup_dir.join(SCRATCH_DIR_NAME)
}

fn same_var(a: &OsStr, b: &str) -> bool {
    // Windows variable names are case-insensitive.
    if cfg!(windows) {
        a.to_string_lossy().eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// The environment `claude auth login` gets for a scratch sign-in, built from
/// `env`'s variables.
///
/// With `open_browser` the caller's own `BROWSER`, if any, is left to choose
/// what opens the link.
pub fn sign_in_env(env: &Env, scratch: &Path, open_browser: bool) -> Vec<(OsString, OsString)> {
    let mut replaced: Vec<&str> = vec!["CLAUDE_CONFIG_DIR", "ANTHROPIC_CONFIG_DIR"];
    if !open_browser {
        replaced.push("BROWSER");
    }
    let dropped = |name: &OsStr| {
        AUTH_OVERRIDE_ENV_VARS
            .iter()
            .chain(SIGN_IN_ENV_DROPPED)
            .chain(&replaced)
            .any(|d| same_var(name, d))
    };
    let mut vars: Vec<(OsString, OsString)> = env
        .vars()
        .iter()
        .filter(|(k, _)| !dropped(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    vars.push(("CLAUDE_CONFIG_DIR".into(), scratch.as_os_str().to_owned()));
    vars.push((
        "ANTHROPIC_CONFIG_DIR".into(),
        scratch.join("anthropic").into_os_string(),
    ));
    if !open_browser {
        vars.push(("BROWSER".into(), "true".into()));
    }
    vars
}

/// `claude auth login` with the account hint and SSO flag passed on.
pub fn sign_in_command(claude_bin: &Path, email: Option<&str>, sso: bool) -> Vec<OsString> {
    let mut command: Vec<OsString> = vec![claude_bin.into(), "auth".into(), "login".into()];
    if let Some(email) = email.filter(|e| !e.is_empty()) {
        command.push("--email".into());
        command.push(email.into());
    }
    if sso {
        command.push("--sso".into());
    }
    command
}

/// `shutil.which(name)` over `env`'s `PATH`: the first executable file named
/// `name` (on Windows, `name` plus a `PATHEXT` extension). Unlike Python on
/// Windows, the working directory is not searched first.
pub fn which(env: &Env, name: &str) -> Option<PathBuf> {
    let path = env.var_nonempty("PATH")?;
    let candidates: Vec<OsString> = if env.platform == Platform::Windows {
        let pathext = env
            .var_nonempty("PATHEXT")
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into());
        let mut c: Vec<OsString> = pathext
            .split(';')
            .filter(|e| !e.is_empty())
            .map(|e| format!("{name}{e}").into())
            .collect();
        let lower = name.to_ascii_lowercase();
        if pathext
            .split(';')
            .any(|e| !e.is_empty() && lower.ends_with(&e.to_ascii_lowercase()))
        {
            c.insert(0, name.into());
        }
        c
    } else {
        vec![name.into()]
    };
    std::env::split_paths(path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .flat_map(|dir| candidates.iter().map(move |c| dir.join(c)))
        .find(|p| is_executable(p))
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Run one sign-in and return what it stored; `Ok(None)` when cancelled.
///
/// Errors with [`Error::SignIn`] when Claude Code is missing, another sign-in
/// is running, the sign-in failed, or it left no usable login behind, and
/// with [`Error::CredentialRead`] when the scratch Keychain item stayed
/// unreadable.
pub fn run(env: &Env, backup_dir: &Path, opts: &SignInOptions) -> Result<Option<SignIn>> {
    let Some(claude_bin) = which(env, "claude") else {
        return Err(Error::SignIn(
            "'claude' was not found on PATH. Install Claude Code first.".into(),
        ));
    };
    let Some(_lock) = FileLock::acquire(env, &backup_dir.join(LOCK_FILE_NAME), Duration::ZERO)?
    else {
        return Err(Error::SignIn(
            "Another cswap login is in progress. Finish or cancel it first.".into(),
        ));
    };
    let scratch = scratch_dir(backup_dir);
    let result = run_in_scratch(env, &scratch, &claude_bin, opts);
    remove_scratch(env, &scratch);
    result
}

fn run_in_scratch(
    env: &Env,
    scratch: &Path,
    claude_bin: &Path,
    opts: &SignInOptions,
) -> Result<Option<SignIn>> {
    if !remove_scratch(env, scratch) {
        return Err(Error::SignIn(format!(
            "Could not clear what an earlier sign-in left behind: the directory {} \
             or, on macOS, its Keychain item. A locked or busy Keychain is the usual \
             cause. Retry, and remove the directory if it is still there.",
            scratch.display()
        )));
    }
    env.check_write(scratch)?;
    create_private_dir(scratch)?;
    let argv = sign_in_command(claude_bin, opts.email.as_deref(), opts.sso);
    let status = Command::new(&argv[0])
        .args(&argv[1..])
        .env_clear()
        .envs(sign_in_env(env, scratch, opts.open_browser))
        .current_dir(scratch)
        .status()?;
    if !status.success() {
        let code = match status.code() {
            Some(code) => code,
            None => {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    // SIGINT: the person pressed Ctrl-C at Claude Code's prompt.
                    if status.signal() == Some(2) {
                        return Ok(None);
                    }
                    -status.signal().unwrap_or(1)
                }
                #[cfg(not(unix))]
                {
                    -1
                }
            }
        };
        return Err(Error::SignIn(format!(
            "Claude Code's sign-in did not complete (exit {code}). Nothing was changed."
        )));
    }
    read_sign_in(env, scratch).map(Some)
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Python truthiness of a JSON value.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// A string field, or `""` when it is missing, empty or not a string.
fn str_field(account: &Map<String, Value>, key: &str) -> String {
    account
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// The `claudeAiOauth` object of a credential (`oauth.extract_oauth_data`).
fn extract_oauth_data(credentials: &str) -> Option<Map<String, Value>> {
    match serde_json::from_str::<Value>(credentials).ok()? {
        Value::Object(mut data) => match data.remove("claudeAiOauth")? {
            Value::Object(o) => Some(o),
            _ => None,
        },
        _ => None,
    }
}

/// The identity and credential Claude Code left in the scratch directory.
fn read_sign_in(env: &Env, scratch: &Path) -> Result<SignIn> {
    let config = std::fs::read_to_string(scratch.join(".claude.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let account = match config {
        Some(Value::Object(mut c)) => match c.remove("oauthAccount") {
            Some(Value::Object(a)) => Some(a),
            _ => None,
        },
        _ => None,
    };
    let Some(account) = account.filter(|a| truthy(a.get("emailAddress"))) else {
        return Err(Error::SignIn(
            "Claude Code finished the sign-in without recording an account. \
             Nothing was changed."
                .into(),
        ));
    };
    let email = match &account["emailAddress"] {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    // The exact string exported as CLAUDE_CONFIG_DIR: the Keychain item's name
    // is a hash of it.
    let credentials = read_config_dir_credentials_strict(env, &scratch.to_string_lossy())?;
    let tokens = credentials
        .as_deref()
        .filter(|c| !c.is_empty())
        .and_then(extract_oauth_data);
    let usable = tokens
        .as_ref()
        .is_some_and(|t| truthy(t.get("accessToken")) && truthy(t.get("refreshToken")));
    let (Some(credentials), true) = (credentials, usable) else {
        return Err(Error::SignIn(format!(
            "Claude Code finished the sign-in for {email} but stored no subscription \
             login (a Console sign-in stores an API key instead). Nothing was changed."
        )));
    };
    Ok(SignIn {
        email,
        organization_uuid: str_field(&account, "organizationUuid"),
        organization_name: str_field(&account, "organizationName"),
        account_uuid: str_field(&account, "accountUuid"),
        credentials,
        config: pyjson::dumps(&json!({ "oauthAccount": account })),
    })
}

/// `session.read_config_dir_credentials(config_dir, strict_keychain=True)`.
///
/// On macOS the profile's Keychain items are tried first, in
/// [`keychain_services`] order; an absent item is Claude Code's own signal to
/// read the file. An unreadable Keychain (locked, denied, timed out) is read
/// once more and then fails the read: the file may predate the sign-in, and
/// taking it would file one account's email against another's token.
fn read_config_dir_credentials_strict(env: &Env, config_dir: &str) -> Result<Option<String>> {
    let directory = Path::new(config_dir);
    if !directory.is_dir() {
        return Ok(None);
    }
    if env.platform == Platform::MacOs {
        let account = keychain_account_name(env);
        for service in keychain_services(config_dir, None) {
            let mut attempts = STRICT_KEYCHAIN_ATTEMPTS;
            let creds = loop {
                match env.keychain.get(&service, &account) {
                    Ok(v) => break v,
                    Err(e) => {
                        attempts -= 1;
                        if attempts == 0 {
                            return Err(Error::CredentialRead(format!(
                                "Keychain entry for profile {config_dir} is unreadable \
                                 (locked or busy) — unlock the keychain and retry: {e}"
                            )));
                        }
                        env.clock.sleep(STRICT_KEYCHAIN_RETRY_DELAY);
                    }
                }
            };
            if let Some(c) = creds.filter(|c| !c.is_empty()) {
                return Ok(Some(c));
            }
        }
    }
    // A missing or byte-corrupt file is "no readable credential material".
    Ok(std::fs::read_to_string(directory.join(".credentials.json")).ok())
}

/// Delete the scratch directory's Keychain item (`session.delete_macos_keychain_entry`).
/// `false` when the delete failed and the item may still be there; `true` when
/// it is gone, was absent, or this is not macOS.
fn delete_scratch_keychain_item(env: &Env, scratch: &Path) -> bool {
    if env.platform != Platform::MacOs {
        return true;
    }
    env.keychain
        .delete(
            &keychain_service_name(&scratch.to_string_lossy()),
            &keychain_account_name(env),
        )
        .is_ok()
}

/// Delete the scratch directory and its Keychain item, if either exists.
/// `false` when one of them may still be there.
fn remove_scratch(env: &Env, scratch: &Path) -> bool {
    let item_gone = delete_scratch_keychain_item(env, scratch);
    if env.check_write(scratch).is_ok() {
        let _ = std::fs::remove_dir_all(scratch);
    }
    item_gone && !scratch.exists()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::keychain::{Keychain, MemoryKeychain};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    const CREDS: &str = r#"{"claudeAiOauth": {"accessToken": "sk-ant-oat01-NEW", "refreshToken": "rt-new", "expiresAt": 99999999999000}}"#;
    const ACCOUNT: &str = r#"{"emailAddress": "b@example.com", "accountUuid": "u-b", "organizationUuid": "org-b", "organizationName": "B Org"}"#;

    /// A Keychain holding items as files under one directory, so the fake
    /// `claude` script can write the item a real sign-in would.
    #[derive(Debug)]
    struct FileKeychain {
        dir: PathBuf,
        fail_deletes: AtomicBool,
        fail_gets: AtomicBool,
    }

    impl FileKeychain {
        fn file(&self, service: &str, account: &str) -> PathBuf {
            self.dir.join(format!("{service}@{account}"))
        }
    }

    impl Keychain for FileKeychain {
        fn get(&self, service: &str, account: &str) -> Result<Option<String>> {
            if self.fail_gets.load(Ordering::SeqCst) {
                return Err(Error::Keychain("busy".into()));
            }
            Ok(std::fs::read_to_string(self.file(service, account)).ok())
        }
        fn exists(&self, service: &str, account: &str) -> bool {
            self.file(service, account).exists()
        }
        fn set(&self, service: &str, account: &str, value: &str) -> Result<()> {
            std::fs::write(self.file(service, account), value)?;
            Ok(())
        }
        fn delete(&self, service: &str, account: &str) -> Result<()> {
            if self.fail_deletes.load(Ordering::SeqCst) {
                return Err(Error::Keychain("busy".into()));
            }
            let _ = std::fs::remove_file(self.file(service, account));
            Ok(())
        }
    }

    /// The fake `claude auth login`. It records its argv, environment and
    /// working directory under `rec/`, then leaves what a real sign-in leaves.
    /// `FAKE_*` variables steer it.
    const FAKE_CLAUDE: &str = r#"#!/bin/sh
rec="$FAKE_REC"
printf '%s\n' "$@" > "$rec/argv"
env > "$rec/env"
pwd -P > "$rec/cwd"
if [ -e "$CLAUDE_CONFIG_DIR/leftover" ]; then echo yes > "$rec/leftover"; else echo no > "$rec/leftover"; fi
echo called >> "$rec/calls"
if [ -n "$FAKE_SIGINT" ]; then kill -INT $$; fi
if [ -n "$FAKE_ACCOUNT" ]; then
  printf '{"oauthAccount": %s, "userID": "x"}' "$FAKE_ACCOUNT" > "$CLAUDE_CONFIG_DIR/.claude.json"
fi
if [ -n "$FAKE_CREDS" ]; then
  if [ -n "$FAKE_KEYCHAIN_FILE" ]; then
    printf '%s' "$FAKE_CREDS" > "$FAKE_KEYCHAIN_FILE"
  else
    printf '%s' "$FAKE_CREDS" > "$CLAUDE_CONFIG_DIR/.credentials.json"
  fi
fi
exit "${FAKE_RC:-0}"
"#;

    struct Fx {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        backup: PathBuf,
        rec: PathBuf,
        bin: PathBuf,
        env: Env,
    }

    impl Fx {
        fn new(platform: Platform) -> Fx {
            let tmp = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(tmp.path()).unwrap();
            let backup = root.join("backup");
            let rec = root.join("rec");
            let bin = root.join("bin");
            for d in [&backup, &rec, &bin] {
                std::fs::create_dir_all(d).unwrap();
            }
            let claude = bin.join("claude");
            std::fs::write(&claude, FAKE_CLAUDE).unwrap();
            std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
            let env = Env::sandbox(&root, platform)
                .with_var("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .with_var("USER", "tester")
                .with_var("FAKE_REC", rec.as_os_str())
                .with_var("FAKE_ACCOUNT", ACCOUNT)
                .with_var("FAKE_CREDS", CREDS);
            Fx {
                _tmp: tmp,
                root,
                backup,
                rec,
                bin,
                env,
            }
        }

        fn linux() -> Fx {
            Fx::new(Platform::Linux)
        }

        fn var(&mut self, name: &str, value: impl Into<OsString>) {
            self.env = self.env.clone().with_var(name, value);
        }

        fn unset(&mut self, name: &str) {
            self.env = self.env.clone().without_var(name);
        }

        fn run(&self, opts: SignInOptions) -> Result<Option<SignIn>> {
            run(&self.env, &self.backup, &opts)
        }

        fn ok(&self) -> SignIn {
            self.run(SignInOptions::default()).unwrap().unwrap()
        }

        fn scratch(&self) -> PathBuf {
            scratch_dir(&self.backup)
        }

        fn argv(&self) -> Vec<String> {
            std::fs::read_to_string(self.rec.join("argv"))
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect()
        }

        fn child_env(&self) -> std::collections::BTreeMap<String, String> {
            std::fs::read_to_string(self.rec.join("env"))
                .unwrap()
                .lines()
                .filter_map(|l| l.split_once('='))
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect()
        }

        fn calls(&self) -> usize {
            std::fs::read_to_string(self.rec.join("calls"))
                .map(|s| s.lines().count())
                .unwrap_or(0)
        }

        fn rec(&self, name: &str) -> String {
            std::fs::read_to_string(self.rec.join(name))
                .unwrap()
                .trim()
                .to_owned()
        }

        /// macOS with a file-backed Keychain the fake `claude` writes into.
        fn mac_keychain(&mut self) -> (Arc<FileKeychain>, String, String) {
            let dir = self.root.join("keychain");
            std::fs::create_dir_all(&dir).unwrap();
            let kc = Arc::new(FileKeychain {
                dir,
                fail_deletes: AtomicBool::new(false),
                fail_gets: AtomicBool::new(false),
            });
            self.env = self.env.clone().with_keychain(kc.clone());
            self.env.platform = Platform::MacOs;
            let service = keychain_service_name(&self.scratch().to_string_lossy());
            let account = "tester".to_owned();
            self.var(
                "FAKE_KEYCHAIN_FILE",
                kc.file(&service, &account).into_os_string(),
            );
            (kc, service, account)
        }
    }

    fn sign_in_error(r: Result<Option<SignIn>>) -> String {
        match r {
            Err(Error::SignIn(m)) => m,
            other => panic!("expected a SignIn error, got {other:?}"),
        }
    }

    #[test]
    fn returns_what_claude_code_stored_and_removes_the_scratch_dir() {
        let fx = Fx::linux();
        let result = fx.ok();

        assert_eq!(result.email, "b@example.com");
        assert_eq!(result.account_uuid, "u-b");
        assert_eq!(result.organization_uuid, "org-b");
        assert_eq!(result.organization_name, "B Org");
        assert_eq!(result.credentials, CREDS);
        // Only the account section is kept: a switch splices that and nothing else.
        assert_eq!(
            result.config,
            format!(r#"{{"oauthAccount": {ACCOUNT}}}"#),
            "json.dumps of the account, key order kept"
        );
        assert_eq!(fx.argv(), ["auth", "login"]);
        assert_eq!(fx.rec("cwd"), fx.scratch().to_string_lossy());
        assert!(!fx.scratch().exists());
        assert!(fx.backup.join(LOCK_FILE_NAME).exists());
    }

    #[test]
    fn a_personal_account_reads_as_an_empty_organization() {
        let mut fx = Fx::linux();
        fx.var(
            "FAKE_ACCOUNT",
            r#"{"emailAddress": "p@example.com", "accountUuid": "u-p", "organizationUuid": null}"#,
        );
        let result = fx.ok();
        assert_eq!(
            (
                result.organization_uuid.as_str(),
                result.organization_name.as_str()
            ),
            ("", "")
        );
    }

    #[test]
    fn the_email_hint_and_sso_flag_are_passed_to_claude_code() {
        let fx = Fx::linux();
        fx.run(SignInOptions {
            email: Some("b@example.com".into()),
            sso: true,
            open_browser: false,
        })
        .unwrap()
        .unwrap();
        assert_eq!(
            fx.argv(),
            ["auth", "login", "--email", "b@example.com", "--sso"]
        );
    }

    #[test]
    fn the_child_environment_points_only_at_the_scratch_dir() {
        // Every variable that would send the login elsewhere, or replace the
        // browser sign-in, is gone; unrelated ones (a proxy) are kept.
        let mut fx = Fx::linux();
        let dropped = [
            "CLAUDE_SECURESTORAGE_CONFIG_DIR",
            "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
            "CLAUDE_CODE_OAUTH_SCOPES",
            "CLAUDE_CODE_FORCE_WINDOWS_CREDMAN",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
            "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
        ];
        for name in dropped {
            fx.var(name, "set-by-the-caller");
        }
        fx.var("CLAUDE_CONFIG_DIR", "/somewhere/else");
        fx.var("ANTHROPIC_CONFIG_DIR", "/somewhere/else");
        fx.var("HTTPS_PROXY", "http://proxy:3128");
        fx.ok();

        let child = fx.child_env();
        let scratch = fx.scratch();
        assert_eq!(child["CLAUDE_CONFIG_DIR"], scratch.to_string_lossy());
        // Claude Code reads this value as "there is no browser to open".
        assert_eq!(child["BROWSER"], "true");
        assert_eq!(
            Path::new(&child["ANTHROPIC_CONFIG_DIR"]).parent(),
            Some(scratch.as_path())
        );
        assert_eq!(child["HTTPS_PROXY"], "http://proxy:3128");
        for name in dropped {
            assert!(!child.contains_key(name), "{name} reached the child");
        }
    }

    #[test]
    fn the_child_environment_comes_from_env_not_the_process() {
        let mut fx = Fx::linux();
        fx.var("ONLY_IN_ENV", "1");
        fx.ok();
        let child = fx.child_env();
        assert_eq!(child.get("ONLY_IN_ENV").map(String::as_str), Some("1"));
        assert!(!child.contains_key("HOME"), "the sandbox Env has no HOME");
    }

    #[test]
    fn asking_for_the_browser_leaves_the_callers_opener_in_charge() {
        for callers in [None, Some("/opt/bin/my-private-browser")] {
            let mut fx = Fx::linux();
            match callers {
                Some(b) => fx.var("BROWSER", b),
                None => fx.unset("BROWSER"),
            }
            fx.run(SignInOptions {
                open_browser: true,
                ..Default::default()
            })
            .unwrap()
            .unwrap();
            assert_eq!(fx.child_env().get("BROWSER").map(String::as_str), callers);
        }
    }

    #[test]
    fn a_failed_sign_in_is_an_error_and_leaves_nothing_behind() {
        let mut fx = Fx::linux();
        fx.var("FAKE_RC", "1");
        assert!(sign_in_error(fx.run(SignInOptions::default())).contains("exit 1"));
        assert!(!fx.scratch().exists());
    }

    #[test]
    fn ctrl_c_is_a_cancellation_not_an_error() {
        let mut fx = Fx::linux();
        fx.var("FAKE_SIGINT", "1");
        assert_eq!(fx.run(SignInOptions::default()).unwrap(), None);
        assert!(!fx.scratch().exists());
    }

    #[test]
    fn success_without_a_stored_credential_is_an_error() {
        // Exit 0 is not proof: the credential is read back.
        let mut fx = Fx::linux();
        fx.unset("FAKE_CREDS");
        assert!(
            sign_in_error(fx.run(SignInOptions::default()))
                .contains("stored no subscription login")
        );
    }

    #[test]
    fn success_without_a_recorded_account_is_an_error() {
        let mut fx = Fx::linux();
        fx.unset("FAKE_ACCOUNT");
        assert!(
            sign_in_error(fx.run(SignInOptions::default()))
                .contains("without recording an account")
        );
    }

    #[test]
    fn a_login_with_no_refresh_token_is_not_accepted() {
        // An inference-only token cannot be refreshed, so it is not a login a
        // slot can hold.
        let mut fx = Fx::linux();
        fx.var(
            "FAKE_CREDS",
            r#"{"claudeAiOauth": {"accessToken": "sk-ant-oat01-X"}}"#,
        );
        assert!(
            sign_in_error(fx.run(SignInOptions::default()))
                .contains("stored no subscription login")
        );
    }

    #[test]
    fn claude_code_missing_is_reported_before_anything_runs() {
        let mut fx = Fx::linux();
        fx.var("PATH", fx.root.join("empty").into_os_string());
        assert!(sign_in_error(fx.run(SignInOptions::default())).contains("not found on PATH"));
        assert_eq!(fx.calls(), 0);
        assert!(!fx.backup.join(LOCK_FILE_NAME).exists(), "no lock taken");
    }

    #[test]
    fn a_non_executable_claude_is_not_found() {
        let fx = Fx::linux();
        std::fs::set_permissions(
            fx.bin.join("claude"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(sign_in_error(fx.run(SignInOptions::default())).contains("not found on PATH"));
    }

    #[test]
    fn a_second_sign_in_is_refused_while_one_is_running() {
        let fx = Fx::linux();
        let held = FileLock::acquire(&fx.env, &fx.backup.join(LOCK_FILE_NAME), Duration::ZERO)
            .unwrap()
            .unwrap();
        assert!(sign_in_error(fx.run(SignInOptions::default())).contains("in progress"));
        drop(held);
        assert_eq!(fx.calls(), 0);
    }

    #[test]
    fn what_a_dead_run_left_behind_is_cleared_before_the_next_one() {
        let fx = Fx::linux();
        let scratch = fx.scratch();
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join("leftover"), "x").unwrap();
        std::fs::write(
            scratch.join(".claude.json"),
            r#"{"oauthAccount": {"emailAddress": "old@example.com"}}"#,
        )
        .unwrap();

        let result = fx.ok();
        assert_eq!(fx.rec("leftover"), "no");
        assert_eq!(result.email, "b@example.com");
    }

    #[test]
    fn a_keychain_item_that_cannot_be_cleared_stops_the_sign_in() {
        let mut fx = Fx::linux();
        let (kc, _, _) = fx.mac_keychain();
        kc.fail_deletes.store(true, Ordering::SeqCst);
        assert!(sign_in_error(fx.run(SignInOptions::default())).contains("earlier sign-in"));
        assert_eq!(fx.calls(), 0);
    }

    #[test]
    fn the_scratch_keychain_item_is_read_and_then_deleted() {
        // On macOS the login lands in the Keychain item named after the
        // scratch directory. It is what gets read, and it does not outlive
        // the directory.
        let mut fx = Fx::linux();
        let (kc, service, account) = fx.mac_keychain();
        kc.set(&service, &account, "left by a dead run").unwrap();

        let result = fx.ok();
        assert_eq!(result.credentials, CREDS);
        assert!(!kc.exists(&service, &account));
        assert!(!fx.scratch().exists());
    }

    #[test]
    fn an_earlier_sign_ins_keychain_item_is_never_read_back() {
        // The item an earlier sign-in left cannot be deleted. The read-back
        // takes the item before the credential file, so the sign-in does not
        // start.
        let mut fx = Fx::linux();
        let (kc, service, account) = fx.mac_keychain();
        kc.set(&service, &account, "another account's login")
            .unwrap();
        kc.fail_deletes.store(true, Ordering::SeqCst);
        assert!(sign_in_error(fx.run(SignInOptions::default())).contains("earlier sign-in"));
        assert_eq!(fx.calls(), 0);
    }

    #[test]
    fn an_unreadable_keychain_fails_the_read_back_after_a_retry() {
        let mut fx = Fx::linux();
        let (kc, _, _) = fx.mac_keychain();
        // The item is written, but the Keychain is locked when it is read;
        // the file the sign-in also left must not be taken instead.
        fx.unset("FAKE_KEYCHAIN_FILE");
        kc.fail_gets.store(true, Ordering::SeqCst);
        let before = fx.env.clock.now();
        match fx.run(SignInOptions::default()) {
            Err(Error::CredentialRead(m)) => assert!(m.contains("unreadable")),
            other => panic!("expected CredentialRead, got {other:?}"),
        }
        assert_eq!(
            fx.env.clock.now().duration_since(before).unwrap(),
            STRICT_KEYCHAIN_RETRY_DELAY,
            "one retry"
        );
        assert!(!fx.scratch().exists());
    }

    #[test]
    fn an_absent_keychain_item_falls_back_to_the_credential_file() {
        let mut fx = Fx::linux();
        fx.mac_keychain();
        fx.unset("FAKE_KEYCHAIN_FILE");
        assert_eq!(fx.ok().credentials, CREDS);
    }

    #[test]
    fn off_macos_the_keychain_is_not_touched() {
        let fx = Fx::linux();
        let kc = MemoryKeychain::new();
        let service = keychain_service_name(&fx.scratch().to_string_lossy());
        kc.set(&service, "tester", "x").unwrap();
        let env = fx.env.clone().with_keychain(Arc::new(kc));
        run(&env, &fx.backup, &SignInOptions::default())
            .unwrap()
            .unwrap();
        assert!(env.keychain.exists(&service, "tester"));
    }

    #[test]
    fn which_finds_only_executables_on_envs_path() {
        let mut fx = Fx::linux();
        assert_eq!(which(&fx.env, "claude"), Some(fx.bin.join("claude")));
        fx.unset("PATH");
        assert_eq!(which(&fx.env, "claude"), None);
    }
}
