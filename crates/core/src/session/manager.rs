//! [`SessionManager`]: the launch (`cswap run`), the profile bootstrap and its
//! validation. Ports `SessionManager.run` through `_is_session_valid`.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{Map, Value};

use super::{
    AUTH_OVERRIDE_ENV_VARS, AUTH_STATUS_TIMEOUT, BOOTSTRAP_LOCK_TIMEOUT, HISTORY_ITEMS,
    MIGRATION_LOCK_TIMEOUT, STAGED_CLEANUP_LOCK_TIMEOUT, artifacts_say_usable, clear_session_stale,
    delete_macos_keychain_entry, is_session_stale, load_json_object, probe_env,
    profile_is_quiescent, read_session_credentials, scan_live_sessions, session_dir_for,
};
use crate::claude_locks::DEFAULT_TIMEOUT as CLAUDE_LOCK_TIMEOUT;
use crate::credentials::{BackupLayout, CredentialStore, looks_like_api_key};
use crate::fsutil::{WriteOptions, atomic_write_text, is_link};
use crate::locking::FileLock;
use crate::oauth::{self, RefreshOutcome};
use crate::paths::default_global_config_path;
use crate::process_detection::ClaudeSession;
use crate::settings::load_run_settings;
use crate::signin::which;
use crate::switcher::Switcher;
use crate::{Error, Result, pyjson};

/// What `cswap run` hands to Claude Code: the program, its arguments (without
/// `argv[0]`, which is the program) and its complete environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<OsString, OsString>,
}

/// Hands the terminal to Claude Code and returns the exit code cswap should
/// exit with. [`exec_launch`] is the real one; tests record the [`Launch`].
pub type Executor = Box<dyn Fn(&Launch) -> Result<i32>>;

/// The launch options of `cswap run`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunOptions {
    /// Share the customizations ([`super::SHARED_ITEMS`]) and mirror
    /// `mcpServers`; `false` is `--no-share`.
    pub share: bool,
    /// `--share-history` (`Some(true)`) / `--no-share-history`
    /// (`Some(false)`); `None` leaves it to `run.shareHistory`.
    pub share_history: Option<bool>,
    /// `--require-session`: refuse instead of running plain claude when the
    /// account is the active default login.
    pub require_session: bool,
}

impl Default for RunOptions {
    fn default() -> Self {
        RunOptions {
            share: true,
            share_history: None,
            require_session: false,
        }
    }
}

/// Hand the terminal to Claude Code.
///
/// POSIX: `exec` replaces the cswap process entirely (no lock is held by
/// then, and cswap's lock files are opened close-on-exec), so this returns
/// only when the exec failed. Windows: `exec` detaches from the console
/// confusingly, so cswap stays resident as a thin wrapper, ignores Ctrl+C
/// itself (it goes to Claude Code, which shares the console) and returns
/// Claude Code's exit code, or 130 when a Ctrl+C arrived.
pub fn exec_launch(launch: &Launch) -> Result<i32> {
    let mut cmd = Command::new(&launch.program);
    cmd.args(&launch.args).env_clear().envs(&launch.env);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(Error::Io(cmd.exec()))
    }
    #[cfg(windows)]
    {
        windows_ctrl_c::install();
        let status = cmd.status()?;
        if windows_ctrl_c::seen() {
            return Ok(130);
        }
        Ok(status.code().unwrap_or(1))
    }
}

#[cfg(windows)]
mod windows_ctrl_c {
    use std::sync::atomic::{AtomicBool, Ordering};

    static SEEN: AtomicBool = AtomicBool::new(false);

    unsafe extern "system" fn handler(ctrl_type: u32) -> i32 {
        // CTRL_C_EVENT (0) and CTRL_BREAK_EVENT (1): Claude Code receives
        // them too; cswap only remembers that one came.
        if ctrl_type <= 1 {
            SEEN.store(true, Ordering::SeqCst);
            return 1;
        }
        0
    }

    pub(super) fn install() {
        // SAFETY: registers a plain function with no captured state.
        unsafe {
            windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(handler), 1);
        }
    }

    pub(super) fn seen() -> bool {
        SEEN.load(Ordering::SeqCst)
    }
}

/// What `claude auth status --json` established about a profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Validity {
    Valid,
    Invalid,
    /// The probe ran and did not answer (timeout, unparseable output).
    Unknown,
    /// `claude` could not be spawned at all.
    Unreachable,
}

/// The waits a session launch uses; tests shorten them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timeouts {
    pub auth_status: Duration,
    pub bootstrap_lock: Duration,
    pub migration_lock: Duration,
    pub staged_cleanup: Duration,
    pub mcp_lock: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts {
            auth_status: AUTH_STATUS_TIMEOUT,
            bootstrap_lock: BOOTSTRAP_LOCK_TIMEOUT,
            migration_lock: MIGRATION_LOCK_TIMEOUT,
            staged_cleanup: STAGED_CLEANUP_LOCK_TIMEOUT,
            mcp_lock: CLAUDE_LOCK_TIMEOUT,
        }
    }
}

/// Bootstraps per-account session profiles and launches Claude Code into
/// them. Borrows the [`Switcher`]; one per launch.
///
/// The CLI's entry point is [`SessionManager::launch`]:
///
/// ```ignore
/// let manager = SessionManager::new(&switcher);
/// let code = manager.launch(args.account.as_deref(), &cwd, &args.claude_args,
///     RunOptions { share: !args.no_share, share_history: args.share_history,
///                  require_session: args.require_session })?;
/// std::process::exit(code);
/// ```
pub struct SessionManager<'a> {
    pub(crate) sw: &'a Switcher,
    /// `<backup>/sessions`.
    pub sessions_dir: PathBuf,
    executor: Executor,
    pub(crate) timeouts: Timeouts,
    /// Filled by the latest merges so the launch can report counts without
    /// re-deriving them: `(moved, quarantined, run_dir)`.
    pub(crate) last_merge_counts: RefCell<(usize, usize, Option<PathBuf>)>,
    /// A deferred migration is explained once per launch, not per item.
    pub(crate) deferral_reported: Cell<bool>,
    /// This launch met history the profile holds on its own (and so tried to
    /// merge it), whatever came of the attempt.
    pub(crate) own_history_found: Cell<bool>,
    /// A history item that cannot be linked here is explained once per
    /// launch, as loudly as sharing was asked for.
    pub(crate) unlinkable_reported: Cell<bool>,
    pub(crate) share_history_asked: Cell<bool>,
    #[cfg(test)]
    pub(crate) hooks: super::tests::kit::SessionHooks,
}

impl<'a> SessionManager<'a> {
    pub fn new(switcher: &'a Switcher) -> Self {
        SessionManager {
            sw: switcher,
            sessions_dir: switcher.backup_dir.join("sessions"),
            executor: Box::new(exec_launch),
            timeouts: Timeouts::default(),
            last_merge_counts: RefCell::new((0, 0, None)),
            deferral_reported: Cell::new(false),
            own_history_found: Cell::new(false),
            unlinkable_reported: Cell::new(false),
            share_history_asked: Cell::new(false),
            #[cfg(test)]
            hooks: Default::default(),
        }
    }

    /// Replace how the terminal is handed over (default [`exec_launch`]).
    pub fn with_executor(mut self, executor: Executor) -> Self {
        self.executor = executor;
        self
    }

    // -- output --------------------------------------------------------------

    pub(crate) fn line(&self, text: &str) {
        self.sw.console.line(text);
    }

    pub(crate) fn dimmed(&self, text: &str) {
        self.sw.console.line(&self.sw.console.printer.dimmed(text));
    }

    pub(crate) fn warning(&self, text: &str) {
        #[cfg(test)]
        self.hooks.warned.borrow_mut().push(text.to_owned());
        self.sw.console.warning(text);
    }

    // -- seams ---------------------------------------------------------------

    /// [`scan_live_sessions`], which the tests can replace.
    pub(crate) fn scan(&self, dir: &Path) -> (Vec<ClaudeSession>, usize) {
        #[cfg(test)]
        if let Some(scan) = self.hooks.scan.borrow().clone() {
            return scan(dir);
        }
        scan_live_sessions(&self.sw.env, dir)
    }

    /// [`profile_is_quiescent`] through [`SessionManager::scan`].
    pub(crate) fn quiescent(&self, dir: &Path) -> bool {
        #[cfg(test)]
        if self.hooks.scan.borrow().is_some() {
            let (sessions, unreadable) = self.scan(dir);
            return sessions.is_empty() && unreadable == 0;
        }
        profile_is_quiescent(&self.sw.env, dir)
    }

    fn consume(&self, num: &str, email: &str, snapshot: &str) -> RefreshOutcome {
        #[cfg(test)]
        if let Some(gate) = self.hooks.gate.borrow().clone() {
            return gate(self.sw, num, email, snapshot);
        }
        self.sw.consume_backup_grant(num, email, snapshot)
    }

    // -- launch --------------------------------------------------------------

    /// `cswap run [ACCOUNT] [-- CLAUDE_ARGS]`: the CLI's one entry point.
    ///
    /// With an account, [`SessionManager::run`]. Without one, the account
    /// mapped to `cwd` (`cswap map`); with no mapping, or one whose account no
    /// longer exists, plain claude on the default login
    /// ([`SessionManager::exec_default`]). Returns the exit code to exit with
    /// (see [`exec_launch`]).
    pub fn launch(
        &self,
        account: Option<&str>,
        cwd: &Path,
        claude_args: &[String],
        opts: RunOptions,
    ) -> Result<i32> {
        if let Some(account) = account {
            return self.run(account, claude_args, opts);
        }
        let (slot, email) = self.sw.slot_for_directory(cwd)?;
        if let Some(slot) = slot {
            return self.run(&slot, claude_args, opts);
        }
        match email {
            Some(email) => self.warning(&format!(
                "Mapped account {email} no longer exists — launching the default account."
            )),
            None => self.dimmed(&format!(
                "No account mapped for {} — launching the default account.",
                cwd.display()
            )),
        }
        self.exec_default(claude_args)
    }

    /// Launch Claude Code as the given account in the current terminal.
    ///
    /// `opts.share_history` is the launch's own choice; `None` leaves it to
    /// `run.shareHistory`. `opts.require_session` turns the same-account fast
    /// path (plain claude on the default login) into a refusal: a wrapper that
    /// hands a terminal to one account per session needs the isolation
    /// guaranteed, and a session on the default login is the one thing an
    /// account switch can later pull out from under it.
    pub fn run(&self, identifier: &str, claude_args: &[String], opts: RunOptions) -> Result<i32> {
        let env = &self.sw.env;
        let claude_bin = which(env, "claude").ok_or_else(|| {
            Error::Session("'claude' was not found on PATH. Install Claude Code first.".into())
        })?;
        // Resolved here for the fast path, which never reaches setup_session.
        // setup_session is handed the request, not the answer: only the
        // request says whether sharing was asked for or defaulted.
        let requested_history = opts.share_history;
        let share_history = self.resolve_share_history(requested_history);

        let (num, email, org) = self.sw.resolve_account(identifier)?;
        // Before the fast path below, which launches and never comes back.
        self.ensure_not_api_key(&num, &email)?;

        let preset = env.var_nonempty("CLAUDE_CONFIG_DIR").map(|v| v.to_owned());
        // Same-account fast path: never create a second credential copy for
        // the account that is already the active default login (two copies of
        // one account drift once the server rotates the refresh token). With
        // CLAUDE_CONFIG_DIR preset (perhaps inside another session's
        // terminal) the default login is still what a session for this
        // account would copy, so it is read from the default profile.
        let current = if preset.is_some() {
            self.default_login_identity()
        } else {
            self.sw.get_current_account()
        };
        let is_current = current.as_ref() == Some(&(email.clone(), org.clone()));
        // A default login with no usable token cannot run claude, and holds
        // no refresh token a session could spend twice, so the account's
        // session profile is the launch that works.
        let signed_out = is_current && self.default_login_signed_out();
        if signed_out {
            self.dimmed(&format!(
                "Account-{num} ({email}) is the default login, but that login holds no usable \
                 token; launching from the stored login in a session profile."
            ));
        }
        if is_current && !signed_out {
            if opts.require_session {
                return Err(Error::Session(format!(
                    "Account-{num} ({email}) is the active default login, so this launch would \
                     run plain claude on the default login rather than in a session profile (a \
                     second copy of the active credential would drift). Switch the default \
                     login to another account first, or run `claude` directly."
                )));
            }
            self.dimmed(&format!(
                "Account-{num} ({email}) is already the active default login — launching claude \
                 directly."
            ));
            self.history_on_the_fast_path(
                &session_dir_for(&self.sw.backup_dir, &num, &email),
                share_history,
            );
            let mut vars = env.vars().clone();
            // Run on the default login, not on the preset profile.
            vars.remove(std::ffi::OsStr::new("CLAUDE_CONFIG_DIR"));
            return self.exec(claude_bin, claude_args, vars);
        }
        if let Some(preset) = &preset {
            self.warning(&format!(
                "CLAUDE_CONFIG_DIR is already set ({}); overriding it for this launch.",
                preset.to_string_lossy()
            ));
        }

        let scrubbed: Vec<&str> = AUTH_OVERRIDE_ENV_VARS
            .iter()
            .copied()
            .filter(|v| env.var_nonempty(v).is_some())
            .collect();
        if !scrubbed.is_empty() {
            self.warning(&format!(
                "Ignoring {} for this session — it would override the selected account inside \
                 Claude Code.",
                scrubbed.join(", ")
            ));
        }

        let (session_dir, num, email) =
            self.setup_session(identifier, opts.share, requested_history)?;

        let p = &self.sw.console.printer;
        self.line(&format!(
            "{} Account-{num} ({email}) {}",
            p.accent("Launching"),
            p.muted("[session mode]")
        ));
        let mut vars = super::probe_env(env, &session_dir);
        vars.insert(
            "CLAUDE_CONFIG_DIR".into(),
            session_dir.as_os_str().to_owned(),
        );
        self.exec(claude_bin, claude_args, vars)
    }

    /// Deal with history the profile holds, on the launch that skips it.
    ///
    /// The fast path is plain claude on `~/.claude`, so what the account's
    /// sessions wrote into its profile is not in front of the user. With
    /// sharing on it is merged now, by the steps a session launch takes: an
    /// account that stays the default login would otherwise never be migrated.
    /// With sharing off it stays apart, and the launch says which history it
    /// uses. History only: nothing here seeds, validates or refreshes the
    /// profile's credentials. A profile with no history of its own (never
    /// used, or already linked) is left alone.
    fn history_on_the_fast_path(&self, session_dir: &Path, share_history: bool) {
        let has_own = HISTORY_ITEMS.iter().any(|name| {
            let p = session_dir.join(name);
            p.exists() && !is_link(&p)
        });
        if !has_own {
            return;
        }
        if share_history {
            self.sync_items(session_dir, &HISTORY_ITEMS, &HISTORY_ITEMS);
        } else {
            self.dimmed(
                "   This launch uses the default login's chat history (~/.claude), not the \
                 account's own.",
            );
        }
    }

    /// Whether this launch shares chat history across accounts.
    ///
    /// `requested` is the launch's own choice and wins; `None` defers to
    /// `run.shareHistory`, which is on unless turned off. Whether each item
    /// can then be linked on this machine is decided per item. The answer is
    /// remembered as asked-for or defaulted, so that report can be as loud as
    /// the asking was.
    pub(crate) fn resolve_share_history(&self, requested: Option<bool>) -> bool {
        self.share_history_asked.set(requested == Some(true));
        requested.unwrap_or_else(|| load_run_settings(&self.sw.backup_dir).share_history)
    }

    /// `(email, org_uuid)` of the default profile's login, if any. Ignores
    /// `CLAUDE_CONFIG_DIR`, like the MCP source read.
    pub(crate) fn default_login_identity(&self) -> Option<(String, String)> {
        let config = load_json_object(&default_global_config_path(&self.sw.env))?;
        let account = config.get("oauthAccount")?.as_object()?;
        let email = account
            .get("emailAddress")
            .filter(|v| oauth::truthy(v))?
            .as_str()?;
        let org = account
            .get("organizationUuid")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Some((email.to_owned(), org.to_owned()))
    }

    /// True only when the default login certainly holds no usable token.
    ///
    /// When a refresh is rejected with `invalid_grant`, Claude Code (2.1.322)
    /// empties both tokens in the credential store and leaves `oauthAccount`
    /// in `.claude.json`. The login still names the account, and every launch
    /// on it stops at "Not logged in" or "Login expired", while the slot's
    /// stored login may still be good. `/logout` does not lead here: it
    /// removes `oauthAccount`, so the account is no longer the default login.
    ///
    /// Read as the fast path's claude would read it: the default profile,
    /// whatever `CLAUDE_CONFIG_DIR` says. An unreadable Keychain, a file read
    /// error, a managed API key or a blob of unknown shape cannot be told
    /// apart from a working login, so they answer false and keep the fast
    /// path. So does a non-empty `CLAUDE_SECURESTORAGE_CONFIG_DIR`: Claude
    /// Code (2.1.322) then resolves its credential store from that value, and
    /// the plaintext half of this read does not follow it.
    pub(crate) fn default_login_signed_out(&self) -> bool {
        #[cfg(test)]
        if let Some(answer) = self.hooks.signed_out.get() {
            return answer;
        }
        let env = &self.sw.env;
        if env
            .var_nonempty("CLAUDE_SECURESTORAGE_CONFIG_DIR")
            .is_some()
        {
            return false;
        }
        let active = if env.var("CLAUDE_CONFIG_DIR").is_some() {
            CredentialStore::new(
                env.clone().without_var("CLAUDE_CONFIG_DIR"),
                BackupLayout::under(&self.sw.backup_dir),
            )
            .read_active_credentials()
        } else {
            self.sw.read_active_credentials()
        };
        let value = match active.value {
            Some(v) if !active.keychain_unavailable && !active.degraded => v,
            _ => return false,
        };
        if value.trim().is_empty() {
            return true;
        }
        if looks_like_api_key(Some(&value)) {
            return false;
        }
        let Some(data) = oauth::extract_oauth_data(&value) else {
            return false;
        };
        if data.get("refreshToken").is_some_and(oauth::truthy) {
            return false;
        }
        if !data.get("accessToken").is_some_and(oauth::truthy) {
            return true;
        }
        // An access token without a refresh token works until it expires.
        let now_ms = oauth::epoch_secs(env.clock.now()) * 1000.0;
        match data.get("expiresAt") {
            Some(Value::Number(n)) => n.as_f64().is_some_and(|e| e <= now_ms),
            _ => false,
        }
    }

    /// Launch plain Claude Code with the current default login.
    ///
    /// Used by `cswap run` (no account) when the working directory has no
    /// mapping, or its mapped account no longer exists. Equivalent to typing
    /// `claude`: the environment passes through unmodified (no profile, no
    /// auth-override scrubbing).
    pub fn exec_default(&self, claude_args: &[String]) -> Result<i32> {
        let env = &self.sw.env;
        let claude_bin = which(env, "claude").ok_or_else(|| {
            Error::Session("'claude' was not found on PATH. Install Claude Code first.".into())
        })?;
        self.exec(claude_bin, claude_args, env.vars().clone())
    }

    fn exec(
        &self,
        program: PathBuf,
        claude_args: &[String],
        env: BTreeMap<OsString, OsString>,
    ) -> Result<i32> {
        (self.executor)(&Launch {
            program,
            args: claude_args.to_vec(),
            env,
        })
    }

    /// Refuse API-key accounts in session mode (not supported yet).
    ///
    /// The bootstrap is OAuth-shaped (it seeds `.credentials.json`, and
    /// validation requires `authMethod == "claude.ai"`), so an API-key account
    /// would otherwise fail validation opaquely.
    fn ensure_not_api_key(&self, num: &str, email: &str) -> Result<()> {
        if self.sw.account_kind(Some(num))? == "api_key" {
            return Err(Error::Session(format!(
                "Account-{num} ({email}) is an API-key account; 'cswap run' (session mode) does \
                 not support API-key accounts yet. Use 'cswap --switch-to' to make it your \
                 default login instead."
            )));
        }
        Ok(())
    }

    // -- bootstrap -----------------------------------------------------------

    /// Ensure a valid session profile exists; returns `(dir, num, email)`.
    ///
    /// `share_history` is read like [`SessionManager::run`]'s: `None` means
    /// `run.shareHistory` decides.
    pub fn setup_session(
        &self,
        identifier: &str,
        share: bool,
        share_history: Option<bool>,
    ) -> Result<(PathBuf, String, String)> {
        #[cfg(test)]
        if let Some(hook) = self.hooks.setup.borrow().clone() {
            hook(share_history)?;
        }
        let share_history = self.resolve_share_history(share_history);
        let (num, email, org) = self.sw.resolve_account(identifier)?;
        // Defense in depth: run() guards before its fast path too.
        self.ensure_not_api_key(&num, &email)?;
        let session_dir = session_dir_for(&self.sw.backup_dir, &num, &email);

        // Deferred invalidation: the backup changed while this profile was
        // live, so its credential is presumed stale even if it still passes
        // the local reuse check. Honoured only when nothing runs against the
        // profile: a second `cswap run` joining a live session must not
        // invalidate under the running claude (the marker survives).
        let stale = is_session_stale(&session_dir) && self.quiescent(&session_dir);

        // Cheap reuse check without the lock: most launches end here.
        if !stale && self.is_session_valid(&session_dir, &email, &org) {
            self.sync_sharing(&session_dir, share, share_history);
            return Ok((session_dir, num, email));
        }

        // One refresh so the profile starts with a fresh access token, BEFORE
        // the bootstrap lock (the gate takes the same non-reentrant lock and
        // POSTs, which must never run under a held lock). The gate re-reads
        // the freshest copy itself and persists by fingerprint CAS; the
        // bootstrap then reads the rotated backup. Failure is not fatal: the
        // stored token may still be valid, and claude refreshes on its own.
        // Setup-token accounts (--add-token) have no refresh token by design
        // and skip this silently.
        let pre_creds = self.sw.read_account_credentials(&num, &email);
        if !pre_creds.is_empty() && has_refresh_token(&pre_creds) {
            let outcome = self.consume(&num, &email, &pre_creds);
            if outcome.error.is_some()
                && outcome
                    .credentials
                    .as_deref()
                    .is_some_and(|c| !c.is_empty())
            {
                // `error == None` is the gate's own "freshened and safe to
                // activate" signal, and credentials being present does NOT
                // imply it: a failed persist returns the successor AND
                // `transient`, with the backup still holding the generation
                // whose grant was just spent. Continuing would seed the profile
                // from that spent generation and claude's first refresh would
                // get invalid_grant. So refuse, with the advice the two
                // demoted shapes need: stashed, retrying is right (the next
                // gate adopts the successor without consuming); not stashed,
                // retrying POSTs the spent predecessor and earns a strike.
                if outcome.stashed {
                    return Err(Error::Session(format!(
                        "Account-{num}'s refreshed credential could not be stored, so the \
                         backup still holds a spent grant. The successor is stashed — please \
                         retry, and the next run adopts it automatically."
                    )));
                }
                return Err(Error::Session(format!(
                    "Account-{num}'s refreshed credential could neither be stored nor stashed, \
                     so the backup holds a spent grant and the successor is gone. Fix the \
                     storage failure first; retrying before that spends nothing but earns a \
                     strike. If the slot strikes, log in again and re-add it: cswap \
                     --add-account --slot {num}"
                )));
            }
            if outcome.error.as_deref() == Some("live-login") {
                // The gate declined: the live login holds this same grant. The
                // bootstrap refuses that copy too; refusing here keeps the
                // "continuing" warning below from preceding it.
                return Err(live_login_error(&num));
            }
            if outcome.error.is_some() {
                self.warning(&format!(
                    "Could not refresh the token for Account-{num}; continuing with the stored \
                     credentials."
                ));
            }
        }

        {
            let _lock = FileLock::hold(
                &self.sw.env,
                &self.sw.lock_file,
                self.timeouts.bootstrap_lock,
            )?;
            // Re-evaluate the marker under the lock, then re-check validity:
            // another `cswap run` may have bootstrapped while we waited.
            if is_session_stale(&session_dir) && self.quiescent(&session_dir) {
                self.sw.invalidate_session_credentials(&num, &email)?;
                clear_session_stale(&self.sw.env, &session_dir);
            }
            if self.is_session_valid(&session_dir, &email, &org) {
                // Valid, but possibly not on the generation WE just paid for:
                // a peer may have bootstrapped while we waited, from a backup
                // that predates our rotation, and its refresh token is the
                // one our gate consumed. Validity is an identity check, not a
                // generation check, so re-seed instead of returning early.
                //
                // Never under a live claude: the bootstrap deletes the
                // profile's Keychain item and overwrites .credentials.json,
                // and the peer has already exec'd into that profile. Deferring
                // costs it a generation it can still refresh from; rewriting
                // costs it the session.
                if !self.profile_matches_backup(&session_dir, &num, &email)
                    && self.quiescent(&session_dir)
                {
                    self.bootstrap(&session_dir, &num, &email)?;
                }
                self.sync_sharing(&session_dir, share, share_history);
                return Ok((session_dir, num, email));
            }

            self.bootstrap(&session_dir, &num, &email)?;
            self.sync_sharing(&session_dir, share, share_history);

            let mut verdict = self.session_validity(&session_dir, &email, &org);
            // Neither probe-failure verdict may reach the cleanup below, which
            // deletes the Keychain item and the whole directory: a probe that
            // did not run is no evidence about the profile. "Do not delete" is
            // not "do not proceed" either: the profile was just seeded from the
            // backup, so the local artifacts answer a timeout here. Only
            // "unreachable" still stops: a session cswap cannot exec into is
            // not a session.
            if verdict == Validity::Unknown
                && artifacts_say_usable(&self.sw.env, &session_dir, &email, &org)
            {
                verdict = Validity::Valid;
            }
            match verdict {
                Validity::Valid => {}
                Validity::Unknown | Validity::Unreachable => {
                    return Err(Error::Session(format!(
                        "Session profile for Account-{num} ({email}) could not be verified: \
                         `claude auth status` did not run or did not answer. The profile is \
                         left in place — check that `claude` is on PATH, then retry."
                    )));
                }
                Validity::Invalid => {
                    self.cleanup_failed_session(&session_dir);
                    return Err(Error::Session(format!(
                        "Session profile for Account-{num} ({email}) failed validation. Log in \
                         with that account and re-add it: cswap --add-account --slot {num}"
                    )));
                }
            }
        }
        // The lock is released here, before any exec.
        Ok((session_dir, num, email))
    }

    /// Is the profile on the same credential generation as the backup?
    ///
    /// Compared by fingerprint, which is what identifies a generation (the
    /// identity is the same across all of them). Unknowable answers are true:
    /// an unreadable backup or profile is no evidence of a mismatch.
    fn profile_matches_backup(&self, session_dir: &Path, num: &str, email: &str) -> bool {
        let profile = read_session_credentials(&self.sw.env, session_dir).unwrap_or_default();
        let backup = self.sw.read_account_credentials(num, email);
        if profile.is_empty() || backup.is_empty() {
            return true;
        }
        oauth::credential_fingerprint(&profile) == oauth::credential_fingerprint(&backup)
    }

    /// Seed the session profile from backup storage. The caller holds the
    /// account lock.
    fn bootstrap(&self, session_dir: &Path, num: &str, email: &str) -> Result<()> {
        let env = &self.sw.env;
        // Checked here, on the login about to be copied, before anything of
        // the profile is touched: the consume gate reports success without its
        // own check when the backup moved after the caller's snapshot. Only a
        // certain match refuses: an unreadable live store is no reason to fail
        // a launch the stored credentials can serve.
        if self
            .sw
            .live_login_holds(&self.sw.read_account_credentials(num, email))
            == Some(true)
        {
            return Err(live_login_error(num));
        }

        // Claude Code reads the Keychain before the plaintext file: a stale
        // hashed item from an earlier profile at this path would shadow the
        // seed.
        delete_macos_keychain_entry(env, session_dir);

        let (creds, unreadable) = self.sw.read_account_credentials_ex(num, email, false);
        if creds.is_empty() {
            if unreadable {
                return Err(Error::Session(format!(
                    "Account-{num}'s backup is in the macOS Keychain but it is unreadable right \
                     now (locked or no GUI session). Retry from a GUI terminal; do not re-add."
                )));
            }
            return Err(Error::Session(format!(
                "Account-{num} has no stored credentials. Re-add with: cswap --add-account \
                 --slot {num}"
            )));
        }

        // No POST here: the pre-lock refresh may already have rotated the
        // backup, and the read above picked that successor up.
        let config_text = self.sw.read_account_config(num, email)?;
        let config_data: Map<String, Value> = if config_text.is_empty() {
            Map::new()
        } else {
            match serde_json::from_str(&config_text) {
                Ok(Value::Object(m)) => m,
                _ => Map::new(),
            }
        };
        let oauth_account = match config_data.get("oauthAccount") {
            Some(v) if oauth::truthy(v) => v.clone(),
            _ => {
                return Err(Error::Session(format!(
                    "Account-{num} has no stored config backup. Re-add with: cswap \
                     --add-account --slot {num}"
                )));
            }
        };

        env.check_write(session_dir)?;
        std::fs::create_dir_all(session_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(session_dir, std::fs::Permissions::from_mode(0o700))?;
        }

        atomic_write_text(
            env,
            &session_dir.join(".credentials.json"),
            &creds,
            WriteOptions::default(),
        )?;

        // Merge the identity seed into any existing .claude.json, so a
        // re-bootstrap keeps the profile's own projects and history. `theme`
        // is load-bearing: Claude Code shows onboarding when
        // `!config.theme || !config.hasCompletedOnboarding`.
        let config_path = session_dir.join(".claude.json");
        let mut existing = if config_path.exists() {
            match std::fs::read_to_string(&config_path)
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            {
                Some(Value::Object(m)) => m,
                _ => Map::new(),
            }
        } else {
            Map::new()
        };
        existing.insert("oauthAccount".into(), oauth_account);
        existing.insert("hasCompletedOnboarding".into(), Value::Bool(true));
        if !existing.contains_key("theme") {
            let theme = config_data
                .get("theme")
                .filter(|v| oauth::truthy(v))
                .cloned()
                .unwrap_or_else(|| Value::String("dark".into()));
            existing.insert("theme".into(), theme);
        }
        atomic_write_text(
            env,
            &config_path,
            &pyjson::dumps_indent2(&Value::Object(existing)),
            WriteOptions::default(),
        )?;

        log::info!(
            "Bootstrapped session profile for account {num} at {}",
            session_dir.display()
        );
        Ok(())
    }

    fn cleanup_failed_session(&self, session_dir: &Path) {
        // Keychain first: Claude Code may have migrated the seed, and the
        // hashed service name cannot be recomputed once the dir is gone. The
        // stale marker is a sibling, so removing the tree does not take it.
        let env = &self.sw.env;
        delete_macos_keychain_entry(env, session_dir);
        if env.check_write(session_dir).is_ok() {
            let _ = std::fs::remove_dir_all(session_dir);
        }
        clear_session_stale(env, session_dir);
    }

    // -- validation ----------------------------------------------------------

    /// What `claude auth status --json` says about the profile.
    ///
    /// A local check only (it makes no API call): a revoked but unexpired
    /// token still passes and fails on first real use.
    ///
    /// `Unknown` and `Unreachable` both mean the PROBE failed, not the
    /// profile, and neither may be read as `Invalid`, on which the caller
    /// deletes the profile. They are split because reuse wants opposite
    /// answers: `Unknown` (the probe ran and did not answer) leans valid, since
    /// on a loaded machine claude's cold start exceeds the 10 s timeout;
    /// `Unreachable` (claude could not be spawned) leans invalid, since a
    /// binary cswap cannot run cannot serve the session either way.
    pub(crate) fn session_validity(&self, session_dir: &Path, email: &str, org: &str) -> Validity {
        if !session_dir.is_dir() {
            return Validity::Invalid;
        }
        let env = &self.sw.env;
        // On Windows `claude` is a `.cmd` shim that a bare "claude" does not
        // resolve to; `which` applies PATHEXT. When it finds nothing the spawn
        // below fails, and that is "unreachable".
        let claude_bin = which(env, "claude").unwrap_or_else(|| PathBuf::from("claude"));
        let mut cmd = Command::new(&claude_bin);
        cmd.args(["auth", "status", "--json"])
            .env_clear()
            .envs(probe_env(env, session_dir));
        let output = match crate::spawn::run(&mut cmd, None, self.timeouts.auth_status) {
            Ok(o) => o,
            Err(crate::spawn::RunError::Timeout(_)) => return Validity::Unknown,
            Err(crate::spawn::RunError::Io(_)) => return Validity::Unreachable,
        };
        if output.code() != 0 {
            return Validity::Invalid;
        }
        let Ok(status) = serde_json::from_slice::<Value>(&output.stdout) else {
            return Validity::Unknown;
        };
        let Value::Object(status) = status else {
            return Validity::Unknown;
        };
        if status.get("loggedIn") != Some(&Value::Bool(true)) {
            return Validity::Invalid;
        }
        // Verified against Claude Code 2.1.175; an environment API key reports
        // another method, and the probe environment drops those anyway.
        if status.get("authMethod").and_then(Value::as_str) != Some("claude.ai") {
            return Validity::Invalid;
        }
        if status.get("email").and_then(Value::as_str) != Some(email) {
            return Validity::Invalid;
        }
        // Lenient org check: only when both sides have a value, so schema
        // drift degrades to email-only validation instead of false negatives.
        if let Some(status_org) = status.get("orgId").filter(|v| oauth::truthy(v))
            && !org.is_empty()
            && status_org.as_str() != Some(org)
        {
            return Validity::Invalid;
        }
        Validity::Valid
    }

    /// Whether the profile is usable as far as cswap can tell (best effort).
    ///
    /// `Unknown` is decided from local artifacts rather than blanket true:
    /// credential material must not be definitely absent (Keychain-aware:
    /// Claude Code migrates a macOS profile's credential into the Keychain and
    /// deletes the plaintext seed) and the recorded identity must not have
    /// drifted (an in-session `/login` to another account). `Unreachable`
    /// answers false without consulting artifacts. Callers that DESTROY on a
    /// negative must use [`SessionManager::session_validity`] instead.
    pub(crate) fn is_session_valid(&self, session_dir: &Path, email: &str, org: &str) -> bool {
        #[cfg(test)]
        if let Some(hook) = self.hooks.valid.borrow().clone()
            && let Some(answer) = hook(session_dir)
        {
            return answer;
        }
        match self.session_validity(session_dir, email, org) {
            Validity::Unknown => artifacts_say_usable(&self.sw.env, session_dir, email, org),
            v => v == Validity::Valid,
        }
    }
}

/// The refusal to copy the live login into a session profile: two Claude
/// Codes on one refresh token invalidate each other.
fn live_login_error(num: &str) -> Error {
    Error::Session(format!(
        "Account-{num}'s stored login is the live login right now, so a session would be a \
         second copy of the same login. Run 'cswap --switch-to {num}' so cswap treats it as the \
         active account, then start claude normally."
    ))
}

/// Whether a credential carries a refresh token; an unknown shape answers
/// true and lets the refresh attempt decide.
pub(crate) fn has_refresh_token(creds: &str) -> bool {
    let Ok(Value::Object(data)) = serde_json::from_str::<Value>(creds) else {
        return true;
    };
    match data.get("claudeAiOauth") {
        None => false,
        Some(Value::Object(o)) => o.get("refreshToken").is_some_and(oauth::truthy),
        Some(_) => true,
    }
}
