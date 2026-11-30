//! macOS Keychain access through the `security` tool. Ports `macos_keychain.py`.
//!
//! Items are created and read by the stable `/usr/bin/security` binary, never
//! through the Security framework in-process: that would tie an item's access
//! to the cswap binary, which changes on every upgrade, and macOS would then
//! show a "wants to use your keychain" prompt. Claude Code also goes through
//! `security`, so the program that creates an item is the one that reads it.
//!
//! The command shapes mirror Claude Code's `utils/secureStorage/macOsKeychainStorage.ts`:
//!
//! - writes hex-encode the value (`-X`) and pipe the command through `security -i`
//!   so the secret never appears in argv. They fall back to argv only when the
//!   line would overflow `security -i`'s 4096-byte stdin buffer, which would cut
//!   it mid-argument and corrupt the item (Claude Code #30337);
//! - reads use `find-generic-password -w`. Exit code 44 means not found and any
//!   other failure is an error, so a miss is never confused with a locked or
//!   denied Keychain.
//!
//! Values must be printable text: `-w` prints non-printable data hex-encoded.
//! Credentials are ASCII JSON, so this holds.

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use crate::keychain::Keychain;
use crate::spawn::{self, RunError};
use crate::{Env, Error, Result};

/// `security -i` reads stdin with a 4096-byte `fgets` buffer; 64 bytes of headroom.
pub const SECURITY_STDIN_LINE_LIMIT: usize = 4096 - 64;
const NOT_FOUND_RC: i32 = 44;
/// A healthy Keychain answers in well under 100 ms. Kept short because a
/// credential operation that falls back to a file may be followed by a cleanup spawn.
pub const TIMEOUT: Duration = Duration::from_secs(5);
/// Called by absolute path: a credential tool must not run a `security` planted earlier on PATH.
pub const SECURITY: &str = "/usr/bin/security";

/// The account name of the active-credential item, matching Claude Code's
/// `getUsername()` (`macOsKeychainHelpers.ts`): `$USER`, else the OS user name,
/// else `claude-code-user`. A different default on a host without `$USER`
/// (launchd, cron) would point at a different item than Claude Code's.
pub fn keychain_account_name(env: &Env) -> String {
    if let Some(user) = env.var_nonempty("USER") {
        return user.to_string_lossy().into_owned();
    }
    if let Ok(out) = spawn::run(Command::new("/usr/bin/id").arg("-un"), None, TIMEOUT)
        && out.code() == 0
    {
        let name = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !name.is_empty() {
            return name;
        }
    }
    "claude-code-user".into()
}

/// Quote a value for a `security -i` line, which is re-parsed shell-style.
fn quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

/// The Keychain as seen through `security`.
#[derive(Debug, Clone)]
pub struct SecurityKeychain {
    program: PathBuf,
    timeout: Duration,
}

impl Default for SecurityKeychain {
    fn default() -> Self {
        SecurityKeychain {
            program: PathBuf::from(SECURITY),
            timeout: TIMEOUT,
        }
    }
}

impl SecurityKeychain {
    /// A Keychain driven by another program with the same interface; for tests.
    pub fn with_program(program: impl Into<PathBuf>) -> Self {
        SecurityKeychain {
            program: program.into(),
            timeout: TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn run(&self, verb: &str, args: &[&str], stdin: Option<&[u8]>) -> Result<spawn::Output> {
        spawn::run(Command::new(&self.program).args(args), stdin, self.timeout).map_err(|e| match e
        {
            RunError::Timeout(d) => Error::KeychainTimeout(format!(
                "security {verb} timed out after {}s",
                d.as_secs_f64()
            )),
            RunError::Io(e) => Error::Keychain(format!("security {verb}: {e}")),
        })
    }

    fn failed(verb: &str, out: &spawn::Output) -> Error {
        Error::Keychain(format!(
            "security {verb} failed (rc={}): {}",
            out.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

impl Keychain for SecurityKeychain {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>> {
        let verb = "find-generic-password";
        let out = self.run(verb, &[verb, "-a", account, "-w", "-s", service], None)?;
        match out.code() {
            0 => {
                // `-w` prints the value and one newline; strip exactly that.
                let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
                if s.ends_with('\n') {
                    s.pop();
                }
                Ok(Some(s))
            }
            NOT_FOUND_RC => Ok(None),
            _ => Err(Self::failed(verb, &out)),
        }
    }

    /// The read under `timeout` instead of [`TIMEOUT`].
    fn get_waiting(
        &self,
        service: &str,
        account: &str,
        timeout: Duration,
    ) -> Result<Option<String>> {
        self.clone().with_timeout(timeout).get(service, account)
    }

    /// Attribute-only lookup: nothing is decrypted, so it can never prompt.
    /// Never fails: a timeout or error reads as "not there" ("couldn't tell").
    fn exists(&self, service: &str, account: &str) -> bool {
        let verb = "find-generic-password";
        self.run(verb, &[verb, "-a", account, "-s", service], None)
            .is_ok_and(|o| o.code() == 0)
    }

    fn set(&self, service: &str, account: &str, value: &str) -> Result<()> {
        let verb = "add-generic-password";
        let hex_value = hex(value.as_bytes());
        let line = format!(
            "{verb} -U -a {} -s {} -X {hex_value}\n",
            quote(account),
            quote(service)
        );
        let out = if line.len() <= SECURITY_STDIN_LINE_LIMIT {
            self.run(verb, &["-i"], Some(line.as_bytes()))?
        } else {
            // A determined observer can recover hex from argv, but silent
            // corruption is strictly worse.
            self.run(
                verb,
                &[verb, "-U", "-a", account, "-s", service, "-X", &hex_value],
                None,
            )?
        };
        if out.code() != 0 {
            return Err(Self::failed(verb, &out));
        }
        Ok(())
    }

    fn delete(&self, service: &str, account: &str) -> Result<()> {
        let verb = "delete-generic-password";
        let out = self.run(verb, &[verb, "-a", account, "-s", service], None)?;
        match out.code() {
            0 | NOT_FOUND_RC => Ok(()),
            _ => Err(Self::failed(verb, &out)),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::Platform;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    /// A stand-in for `security` that logs its argv and stdin, then prints
    /// `out` and exits with `rc`. The real Keychain is never touched.
    fn fake_security(dir: &Path, rc: i32, out: &str) -> PathBuf {
        let script = dir.join("security");
        let log = dir.join("log");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"ARGS $*\" >> '{log}'\nif [ \"$1\" = -i ]; then cat >> '{log}'; fi\n\
                 printf '%s' '{out}'\nexit {rc}\n",
                log = log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    fn log(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("log")).unwrap_or_default()
    }

    #[test]
    fn get_strips_exactly_one_newline() {
        let tmp = tempfile::tempdir().unwrap();
        let k = SecurityKeychain::with_program(fake_security(tmp.path(), 0, " v \n\n"));
        assert_eq!(k.get("svc", "acct").unwrap().as_deref(), Some(" v \n"));
        assert!(log(tmp.path()).contains("ARGS find-generic-password -a acct -w -s svc"));
    }

    #[test]
    fn rc_44_is_not_found_and_other_codes_are_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let k = SecurityKeychain::with_program(fake_security(tmp.path(), 44, ""));
        assert_eq!(k.get("s", "a").unwrap(), None);
        assert!(k.delete("s", "a").is_ok());
        assert!(!k.exists("s", "a"));
        let k = SecurityKeychain::with_program(fake_security(tmp.path(), 51, ""));
        assert!(matches!(k.get("s", "a"), Err(Error::Keychain(_))));
        assert!(k.delete("s", "a").is_err());
        assert!(k.set("s", "a", "v").is_err());
    }

    #[test]
    fn set_pipes_hex_through_stdin_with_quoted_names() {
        let tmp = tempfile::tempdir().unwrap();
        let k = SecurityKeychain::with_program(fake_security(tmp.path(), 0, ""));
        k.set("Claude Code-credentials", "a\"b", "hi").unwrap();
        let log = log(tmp.path());
        assert!(log.contains("ARGS -i"), "{log}");
        assert!(
            log.contains(r#"-U -a "a\"b" -s "Claude Code-credentials" -X 6869"#),
            "{log}"
        );
        assert!(!log.contains("hi"), "the secret never appears in clear");
    }

    #[test]
    fn set_falls_back_to_argv_past_the_stdin_line_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let k = SecurityKeychain::with_program(fake_security(tmp.path(), 0, ""));
        k.set("svc", "acct", &"x".repeat(2100)).unwrap();
        let log = log(tmp.path());
        assert!(!log.starts_with("ARGS -i"), "{log}");
        assert!(log.contains("-U -a acct -s svc -X 7878"));
    }

    #[test]
    fn a_wedged_keychain_times_out() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("security");
        std::fs::write(&script, "#!/bin/sh\nsleep 10\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let k = SecurityKeychain::with_program(script).with_timeout(Duration::from_millis(200));
        assert!(matches!(k.get("s", "a"), Err(Error::KeychainTimeout(_))));
        assert!(!k.exists("s", "a"));
    }

    #[test]
    fn account_name_prefers_user() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::MacOs).with_var("USER", "someone");
        assert_eq!(keychain_account_name(&env), "someone");
        let env = env.with_var("USER", "");
        assert!(!keychain_account_name(&env).is_empty());
    }
}
