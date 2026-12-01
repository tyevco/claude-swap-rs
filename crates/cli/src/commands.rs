//! Command behaviour: the dispatch half of `cli.py` (`main()`'s dispatch
//! chain and the `_*_command` functions), over a parsed [`Command`].
//!
//! Each command builds a [`Switcher`] (which migrates a legacy backup root
//! first), then installs the logger and runs the storage migrations, as the
//! Python's `ClaudeAccountSwitcher.__init__` does in that order, then refuses
//! to run as root outside a container. Output text is the Python's line for
//! line; the switcher prints its own.
//!
//! Not ported yet, and failing as a handled error: `tui`, `watch`, `menubar`.
//! `upgrade` lives in [`crate::upgrade`]. `purge` on macOS does not yet remove the menu bar's LaunchAgent
//! (`launch_agent` is not ported).

use std::path::PathBuf;

use cswap_core::mappings::{MappingStore, normalize_path};
use cswap_core::settings::{
    SettingValue, effective_settings, format_setting_value, load_settings, load_usage_settings,
    parse_model_names, set_setting, setting_spec, settings_write_path, unrecognized_keys,
    unset_setting,
};
use cswap_core::switcher::login::LoginRequest;
use cswap_core::switcher::{Console, Switcher};
use cswap_core::{Platform, pyjson, switch_history, update_check};
use serde_json::{Value, json};

use crate::parse::{
    AccountSetting, Command, ConfigAction, CurrentField, FallbackAction, SwitchStrategy,
};
use crate::{CommandError, Context, VERSION};

type CmdResult = Result<u8, CommandError>;

const ROOT_REFUSAL: &str = "Error: Do not run this script as root (unless running in a container)";

/// One parsed command, ready to run.
pub struct Run<'a> {
    pub ctx: &'a Context,
    /// The context's console with this run's printer.
    pub console: &'a Console,
    pub command: &'a Command,
    pub debug: bool,
}

impl Run<'_> {
    pub(crate) fn p(&self) -> &cswap_core::printer::Printer {
        &self.console.printer
    }

    fn out(&self, line: &str) {
        self.console.line(line);
    }

    /// `printer.error(msg)`: red, on stderr.
    fn error(&self, msg: &str) {
        self.console.err_line(&self.p().reddened(msg));
    }

    /// `printer.warning(msg, file=sys.stderr)`.
    fn warning_stderr(&self, msg: &str) {
        self.console.err_line(&self.p().yellowed(msg));
    }

    /// `_person_at_terminal`: a person can answer a system prompt. Never for
    /// `--json` (a program reads the result) or the menu bar (launchd runs
    /// it); otherwise stdin and stderr must both be terminals, since stderr
    /// carries the notice that says what the prompt is for.
    pub fn person_at_terminal(&self) -> bool {
        if self.command.json() || matches!(self.command, Command::Menubar { .. }) {
            return false;
        }
        self.ctx.stdin_tty && self.ctx.stderr_tty
    }

    /// `ClaudeAccountSwitcher(debug=..., interactive=...)`: migrate a legacy
    /// backup root and run the storage migrations (in `Switcher::new`), then
    /// set up logging.
    pub(crate) fn switcher(&self, interactive: bool) -> Result<Switcher, CommandError> {
        let switcher = Switcher::new(self.ctx.env.clone(), self.console.clone(), interactive)?;
        if self.ctx.install_logger {
            crate::logging::install(&self.ctx.env, &switcher.backup_dir, self.debug);
        }
        Ok(switcher)
    }

    /// `_guard_root`: refuse to run as root outside a container (POSIX only).
    /// `Some(exit code)` when refused.
    pub(crate) fn refuse_root(&self, switcher: &Switcher) -> Option<u8> {
        if self.ctx.env.platform != Platform::Windows
            && self.ctx.is_root
            && !switcher.is_running_in_container()
        {
            self.error(ROOT_REFUSAL);
            return Some(1);
        }
        None
    }

    /// A path argument, taken against the context's working directory.
    fn path_arg(&self, path: Option<&str>) -> PathBuf {
        match path {
            Some(p) => self.ctx.cwd.join(p),
            None => self.ctx.cwd.clone(),
        }
    }

    /// Run the command; its exit code, or a handled error.
    pub fn dispatch(&self) -> CmdResult {
        match self.command {
            Command::Auto(args) => self.auto(args),
            Command::Upgrade => crate::upgrade::run(self),
            Command::Service { action, json } => self.service(*action, *json),
            Command::Tui | Command::Watch => self.open_app(None),
            Command::Menubar { action, .. } => self.open_app(Some(*action)),
            Command::Config { json, action } => self.config(*json, action),
            Command::Map { account, path } => self.map(account.as_deref(), path.as_deref()),
            Command::Unmap { path } => self.unmap(path.as_deref()),
            Command::Run(args) => self.run_session(args),
            Command::Unclaimed { purge } => self.unclaimed(purge.as_deref()),
            Command::Export {
                path,
                account,
                full,
            } => self.transfer(|sw| {
                cswap_core::transfer::export_accounts(sw, path, account.as_deref(), *full)
            }),
            Command::Import { path, force } => self.transfer(|sw| {
                cswap_core::transfer::import_accounts(sw, path, &mut std::io::stdin(), *force)
            }),
            Command::ImportUsage { path, hold } => self.transfer(|sw| {
                cswap_core::transfer::import_usage(sw, path, &mut std::io::stdin(), *hold)
            }),
            Command::Alias(setting) => self.alias(setting),
            Command::Threshold(setting) => self.threshold(setting),
            Command::Priority(setting) => self.priority(setting),
            Command::Fallback(action) => self.fallback(action),
            Command::Current { json, field } => self.current(*json, *field),
            Command::Swap { first, second } => self.swap(first, second),
            Command::Move { account, slot } => self.move_account(account, slot),
            _ => self.main_command(),
        }
    }

    // -----------------------------------------------------------------------
    // The main parser's commands

    /// `main()`'s dispatch chain, the JSON payload, then the update hint.
    fn main_command(&self) -> CmdResult {
        let switcher = self.switcher(self.person_at_terminal())?;
        if let Some(code) = self.refuse_root(&switcher) {
            return Ok(code);
        }
        let mut payload: Option<Value> = None;
        match self.command {
            Command::Add { slot, alias } => {
                switcher.add_account(*slot, false, alias.as_deref())?;
            }
            Command::AddToken { token, email, slot } => {
                switcher.add_account_from_token(
                    token.as_deref().unwrap_or(""),
                    email.as_deref(),
                    *slot,
                    false,
                )?;
            }
            Command::Login {
                account,
                email,
                sso,
                browser,
                alias,
            } => {
                switcher.login_account(&LoginRequest {
                    identifier: account.as_deref().filter(|a| !a.is_empty()),
                    email: email.as_deref(),
                    sso: *sso,
                    alias: alias.as_deref(),
                    open_browser: *browser,
                })?;
            }
            Command::Remove { account } => switcher.remove_account(account, false)?,
            Command::Disable { account } => switcher.set_account_disabled(account, true)?,
            Command::Enable { account } => switcher.set_account_disabled(account, false)?,
            Command::List { json, token_status } => {
                payload = switcher.list_accounts(*token_status, *json, None)?;
            }
            Command::Switch {
                strategy,
                model,
                json,
            } => payload = self.switch(&switcher, *strategy, model.as_deref(), *json)?,
            Command::SwitchTo {
                target,
                force,
                json,
            } => payload = switcher.switch_to(target, *json, *force)?,
            Command::Status { json } => payload = switcher.status(*json)?,
            Command::Purge => switcher.purge()?,
            _ => unreachable!("every other command is dispatched before main_command"),
        }

        let json = self.command.json();
        if json && let Some(payload) = payload {
            self.out(&pyjson::dumps_indent2(&payload));
        }

        // The passive update hint (never fails). Skipped after purge, so the
        // cache file is not recreated inside the directory just removed, and
        // with --json or `updates.check` off.
        let invocation = update_check::Invocation {
            json,
            purge: matches!(self.command, Command::Purge),
            upgrade: false,
        };
        if let Some(msg) =
            (self.ctx.update_notice)(&self.ctx.env, invocation, VERSION, self.ctx.exe.as_deref())
        {
            self.console
                .err_line(&format!("\n{}", self.p().muted(&msg)));
        }
        Ok(0)
    }

    /// Bare `switch`. Only the usage-aware strategies read model limits:
    /// `--model` wins, otherwise `autoswitch.model` applies (announced by the
    /// switch, never silently). The JSON payload names them when in effect.
    fn switch(
        &self,
        switcher: &Switcher,
        strategy: Option<SwitchStrategy>,
        model: Option<&str>,
        json: bool,
    ) -> Result<Option<Value>, CommandError> {
        let (models, source) = match (strategy, model) {
            (None, _) => (Vec::new(), None),
            (Some(_), Some(m)) => (parse_model_names(Some(m)), Some("cli")),
            (Some(_), None) => {
                let models =
                    parse_model_names(load_settings(&switcher.backup_dir).model.as_deref());
                let source = (!models.is_empty()).then_some("autoswitch.model");
                (models, source)
            }
        };
        let strategy = strategy.map(|s| match s {
            SwitchStrategy::Best => "best",
            SwitchStrategy::NextAvailable => "next-available",
        });
        let mut payload = switcher.switch(strategy, json, &models, source)?;
        if let Some(Value::Object(obj)) = payload.as_mut()
            && !models.is_empty()
        {
            obj.insert("models".into(), json!(models));
            obj.insert("modelSource".into(), json!(source));
        }
        Ok(payload)
    }

    // -----------------------------------------------------------------------
    // Verbs with their own parser

    /// `cswap config [list|get KEY|set KEY VALUE|unset KEY|path] [--json]`.
    ///
    /// Edits settings.json in the backup root (or settings.local.json once
    /// someone has created it) with strict validation, unlike loading, which
    /// forgivingly clamps: a typo'd key or out-of-range value errors here
    /// instead of silently degrading at `cswap auto` time. `list` also names
    /// the keys a hand edit left in the file that nothing reads.
    fn config(&self, json_mode: bool, action: &ConfigAction) -> CmdResult {
        let switcher = self.switcher(false)?;
        if let Some(code) = self.refuse_root(&switcher) {
            return Ok(code);
        }
        let root = switcher.backup_dir.as_path();
        let env = &self.ctx.env;
        let effective = |key: &str| -> Result<(SettingValue, bool), CommandError> {
            let spec = setting_spec(key)?;
            Ok(effective_settings(root)
                .into_iter()
                .find(|(sp, _, _)| std::ptr::eq(*sp, spec))
                .map(|(_, v, s)| (v, s))
                .expect("every spec has an effective value"))
        };
        match action {
            ConfigAction::Path => self.out(&settings_write_path(root).display().to_string()),
            ConfigAction::List => {
                let rows = effective_settings(root);
                let ignored = unrecognized_keys(root);
                if json_mode {
                    let payload = json!({
                        "schemaVersion": 1,
                        "path": settings_write_path(root).display().to_string(),
                        "settings": rows.iter().map(|(spec, value, is_set)| json!({
                            "key": spec.dotted(),
                            "value": value.to_json(),
                            "isSet": is_set,
                        })).collect::<Vec<_>>(),
                        "unrecognized": ignored.iter().map(|item| json!({
                            "key": item.dotted,
                            "suggestion": item.suggestion,
                        })).collect::<Vec<_>>(),
                    });
                    self.out(&pyjson::dumps_indent2(&payload));
                } else {
                    let key_w = rows
                        .iter()
                        .map(|(s, _, _)| s.dotted().chars().count())
                        .max()
                        .unwrap_or(0);
                    let val_w = rows
                        .iter()
                        .map(|(_, v, _)| format_setting_value(v).chars().count())
                        .max()
                        .unwrap_or(0);
                    for (spec, value, is_set) in &rows {
                        let line = format!(
                            "{:<key_w$}  {:<val_w$}",
                            spec.dotted(),
                            format_setting_value(value)
                        );
                        if *is_set {
                            self.out(&line);
                        } else {
                            self.out(&format!("{line}  {}", self.p().dimmed("(default)")));
                        }
                    }
                    for item in &ignored {
                        self.warning_stderr(&format!(
                            "Warning: settings.json: {}",
                            item.describe()
                        ));
                    }
                }
            }
            ConfigAction::Get { key } => {
                let spec = setting_spec(key)?;
                let (value, is_set) = effective(key)?;
                if json_mode {
                    let payload = json!({
                        "schemaVersion": 1,
                        "key": spec.dotted(),
                        "value": value.to_json(),
                        "isSet": is_set,
                    });
                    self.out(&pyjson::dumps_indent2(&payload));
                } else {
                    self.out(&format_setting_value(&value));
                }
            }
            ConfigAction::Set { key, value } => {
                let value = set_setting(env, root, key, value)?;
                self.out(&format!("{key} = {}", format_setting_value(&value)));
                let usage = load_usage_settings(root);
                if key.starts_with("usage.") && usage.fable_probe && !usage.header_probe {
                    // The Fable probe rides on the header probe's request cycle.
                    self.console.err_line(
                        &self
                            .p()
                            .muted("usage.fableProbe does nothing until usage.headerProbe is true"),
                    );
                }
            }
            ConfigAction::Unset { key } => {
                if unset_setting(env, root, key)? {
                    let spec = setting_spec(key)?;
                    let (value, is_set) = effective(key)?;
                    // With settings.local.json in play, settings.json may still set it.
                    let now = if is_set {
                        format!("now {}, from settings.json", format_setting_value(&value))
                    } else {
                        format!("default: {}", format_setting_value(&spec.default()))
                    };
                    self.out(&format!("{key} unset ({now})"));
                } else {
                    let (_, from_base) = effective(key)?;
                    let why = if from_base {
                        "is set in settings.json, which this command does not write"
                    } else {
                        "is not set"
                    };
                    self.console
                        .err_line(&self.p().muted(&format!("{key} {why}; nothing to do")));
                }
            }
        }
        Ok(0)
    }

    /// `cswap map [NUM|EMAIL] [PATH]`: with no account, list the mappings;
    /// otherwise map PATH (default: the working directory) to the account.
    fn map(&self, account: Option<&str>, path: Option<&str>) -> CmdResult {
        let switcher = self.switcher(false)?;
        if let Some(code) = self.refuse_root(&switcher) {
            return Ok(code);
        }
        let Some(account) = account else {
            switcher.list_mappings()?;
            return Ok(0);
        };
        let env = &self.ctx.env;
        let store = MappingStore::new(env.clone(), &switcher.backup_dir);
        let (num, email, org_uuid) = switcher.resolve_account(account)?;
        let target = self.path_arg(path);
        if !target.is_dir() {
            let shown = path.map_or_else(|| target.display().to_string(), str::to_string);
            self.console.warning(&format!(
                "Warning: {shown} is not an existing directory (mapping it anyway)"
            ));
        }
        let previous = store.get(&target);
        store.set(&target, &email, &org_uuid)?;

        let shown = normalize_path(env, &target);
        let mapped = self.p().accent("Mapped");
        let prev_email = previous
            .as_ref()
            .and_then(|p| p.get("email"))
            .and_then(Value::as_str);
        match prev_email {
            Some(prev) if prev != email => self.out(&format!(
                "{mapped} {shown} → Account-{num} ({email}) {}",
                self.p().muted(&format!("(was {prev})"))
            )),
            _ => self.out(&format!("{mapped} {shown} → Account-{num} ({email})")),
        }
        Ok(0)
    }

    /// `cswap unmap [PATH]`: remove a directory → account mapping.
    fn unmap(&self, path: Option<&str>) -> CmdResult {
        let switcher = self.switcher(false)?;
        if let Some(code) = self.refuse_root(&switcher) {
            return Ok(code);
        }
        let store = MappingStore::new(self.ctx.env.clone(), &switcher.backup_dir);
        let target = self.path_arg(path);
        let shown = normalize_path(&self.ctx.env, &target);
        if store.remove(&target)? {
            self.out(&format!("{} {shown}", self.p().accent("Unmapped")));
        } else {
            self.out(&self.p().dimmed(&format!("No mapping for {shown}")));
        }
        Ok(0)
    }

    /// `cswap unclaimed [--purge ID]`: list the stash, or drop one entry.
    ///
    /// The stash holds credential bytes a switch or a consume gate could not
    /// attribute to a slot. Rows normally clear themselves (the next gate pass
    /// adopts or retires them), but two states need a person: a row whose
    /// bytes are unreadable until a keychain is unlocked or a mode is fixed,
    /// and one whose metadata was lost, which no pass can adopt. `--json`
    /// lists only bare ids, so this is where the slot and reason show.
    /// `cswap run`: launch Claude Code as a stored account in this terminal
    /// only. On POSIX a successful launch replaces this process; otherwise the
    /// result is claude's exit code.
    fn run_session(&self, args: &crate::parse::RunArgs) -> CmdResult {
        let console = self.console.stdout_to_stderr();
        let switcher = Switcher::new(self.ctx.env.clone(), console, self.person_at_terminal())?;
        if self.ctx.install_logger {
            crate::logging::install(&self.ctx.env, &switcher.backup_dir, self.debug);
        }
        if let Some(code) = self.refuse_root(&switcher) {
            return Ok(code);
        }
        let manager = cswap_core::session::SessionManager::new(&switcher);
        let code = manager.launch(
            args.account.as_deref(),
            &self.ctx.cwd,
            &args.claude_args,
            cswap_core::session::RunOptions {
                share: !args.no_share,
                share_history: args.share_history,
                require_session: args.require_session,
            },
        )?;
        Ok(u8::try_from(code.clamp(0, 255)).unwrap_or(1))
    }

    /// `tui`, `watch`, `menubar` (and bare `cswap` at a terminal): open the
    /// tray app on the matching view.
    fn open_app(&self, action: Option<crate::parse::MenubarAction>) -> CmdResult {
        let arg = match crate::app::launch_arg(self.command.verb(), action) {
            Ok(arg) => arg,
            Err(msg) => {
                self.warning_stderr(&msg);
                return Ok(1);
            }
        };
        match (self.ctx.launch_app)(&self.ctx.env, self.ctx.exe.as_deref(), arg) {
            Ok(()) => Ok(0),
            // Bare `cswap` at a terminal also lands here: without the app,
            // show what the CLI can do instead of only an error.
            Err(_) if matches!(self.command, Command::Tui) => {
                self.console
                    .line(crate::parse::main_help(&self.ctx.prog).trim_end());
                self.console.err_line(&self.p().dimmed(&format!(
                    "\nThe tray app (dashboard) isn't installed; download its installer from {}",
                    crate::app::TRAY_DOWNLOAD
                )));
                Ok(0)
            }
            Err(e) => {
                self.error(&format!(
                    "Error: could not open the tray app ({e}). Install it from the latest release \
                     ({}; how: {}), or use `{} list` / `{} auto`.",
                    crate::app::TRAY_DOWNLOAD,
                    crate::app::TRAY_INSTALL_DOCS,
                    self.ctx.prog,
                    self.ctx.prog
                ));
                Ok(1)
            }
        }
    }

    /// `export`, `import`, `import-usage`: the transfer module prints its own
    /// messages and reports refusals as errors.
    fn transfer(&self, op: impl FnOnce(&Switcher) -> cswap_core::Result<()>) -> CmdResult {
        let switcher = self.switcher(self.person_at_terminal())?;
        if let Some(code) = self.refuse_root(&switcher) {
            return Ok(code);
        }
        op(&switcher)?;
        Ok(0)
    }

    fn unclaimed(&self, purge: Option<&str>) -> CmdResult {
        let switcher = self.switcher(false)?;
        if let Some(code) = self.refuse_root(&switcher) {
            return Ok(code);
        }
        let entries = switcher.list_unclaimed_credentials();
        if let Some(id) = purge.filter(|id| !id.is_empty()) {
            if !entries.contains_key(id) {
                self.error(&format!("Error: no unclaimed entry {id}"));
                return Ok(1);
            }
            switcher.store().remove_unclaimed_credential(id)?;
            self.out(&format!("{} {id}", self.p().accent("Purged")));
            return Ok(0);
        }
        if entries.is_empty() {
            self.out(&self.p().dimmed("No unclaimed credential entries"));
            return Ok(0);
        }
        let mut ids: Vec<&String> = entries.keys().collect();
        ids.sort();
        for id in ids {
            let meta = &entries[id];
            let slot = py_or(meta.get("configSlot"), "?");
            let reason = py_or(meta.get("reason"), "orphaned (no manifest row)");
            self.out(&format!("{id}  slot {slot}  {reason}"));
        }
        Ok(0)
    }

    /// `cswap alias [NUM|EMAIL] [NAME] [--unset]`.
    fn alias(&self, setting: &AccountSetting) -> CmdResult {
        let switcher = self.switcher(false)?;
        if let Some(code) = self.refuse_root(&switcher) {
            return Ok(code);
        }
        let p = self.p();
        match setting {
            AccountSetting::List => {
                let rows = switcher.list_aliases()?;
                if rows.is_empty() {
                    self.out(&p.dimmed("No aliases set"));
                    return Ok(0);
                }
                self.out(&p.bolded("Aliases:"));
                for (num, name, email) in rows {
                    self.out(&format!(
                        "  {num}: {name} {}",
                        p.muted(&format!("({email})"))
                    ));
                }
            }
            AccountSetting::Unset { account } => {
                let num = switcher.unset_alias(account)?;
                self.out(&format!("{} for Account {num}", p.accent("Removed alias")));
            }
            AccountSetting::Set { account, value } => {
                let (num, normalized) = switcher.set_alias(account, value)?;
                self.out(&format!(
                    "{} '{normalized}' for Account {num}",
                    p.accent("Set alias")
                ));
            }
        }
        Ok(0)
    }

    /// `cswap threshold [NUM|EMAIL|ALIAS] [PCT] [--unset]`.
    ///
    /// The value is validated inside `set_account_threshold`, before any file
    /// is touched, so a rejected value leaves `sequence.json` byte-identical.
    fn threshold(&self, setting: &AccountSetting) -> CmdResult {
        let switcher = self.switcher(false)?;
        if let Some(code) = self.refuse_root(&switcher) {
            return Ok(code);
        }
        match setting {
            AccountSetting::List => self.print_threshold_table(&switcher)?,
            AccountSetting::Unset { account } => switcher.set_account_threshold(account, None)?,
            AccountSetting::Set { account, value } => {
                switcher.set_account_threshold(account, Some(&Value::String(value.clone())))?
            }
        }
        Ok(0)
    }

    /// The global switch-away threshold and every per-account override. The
    /// global line is printed unconditionally: an operator reading a list of
    /// overrides needs to know what the accounts without one use.
    fn print_threshold_table(&self, switcher: &Switcher) -> Result<(), CommandError> {
        let p = self.p();
        let default = load_settings(&switcher.backup_dir).threshold;
        self.out(&p.bolded("Switch-away thresholds:"));
        self.out(&format!(
            "  {}  {}%",
            p.dimmed("global default"),
            pyjson::format_g(default)
        ));
        let mut rows: Vec<(String, f64)> = switcher
            .account_policies()?
            .into_iter()
            .filter_map(|(num, policy)| policy.threshold.map(|t| (num, t)))
            .collect();
        rows.sort_by_key(|(num, _)| match num.parse::<i64>() {
            Ok(n) if num.bytes().all(|b| b.is_ascii_digit()) => (false, n),
            _ => (true, 0),
        });
        if rows.is_empty() {
            self.out(&p.dimmed("  No per-account overrides set"));
            return Ok(());
        }
        for (num, value) in rows {
            self.out(&format!("  Account-{num}  {}%", pyjson::format_g(value)));
        }
        Ok(())
    }

    /// `cswap priority [NUM|EMAIL|ALIAS] [TIER] [--unset]`: set, clear or list
    /// tiers, without enabling the priority strategy.
    fn priority(&self, setting: &AccountSetting) -> CmdResult {
        let switcher = self.switcher(false)?;
        if let Some(code) = self.refuse_root(&switcher) {
            return Ok(code);
        }
        let p = self.p();
        match setting {
            AccountSetting::List => {
                self.out(&p.bolded("Account priorities (higher first; default 0):"));
                for (num, policy) in switcher.account_policies()? {
                    let email = switcher.account_email(&num)?;
                    self.out(&format!("  Account-{num}  {email}  {}", policy.priority));
                }
                self.out(&p.dimmed("Used only by: cswap auto --strategy priority-consume-first"));
            }
            AccountSetting::Unset { account } => switcher.set_account_priority(account, None)?,
            AccountSetting::Set { account, value } => {
                switcher.set_account_priority(account, Some(&Value::String(value.clone())))?
            }
        }
        Ok(0)
    }

    /// `cswap fallback [NUM|EMAIL|ALIAS] [--unset]`, shaped like `priority`:
    /// mark an account as a fallback, clear the mark, or list every account
    /// with its role.
    fn fallback(&self, action: &FallbackAction) -> CmdResult {
        let switcher = self.switcher(false)?;
        if let Some(code) = self.refuse_root(&switcher) {
            return Ok(code);
        }
        let p = self.p();
        match action {
            FallbackAction::List => {
                self.out(
                    &p.bolded("Fallback accounts (used only when no other account has headroom):"),
                );
                let fallbacks = switcher.fallback_account_numbers()?;
                for (num, _) in switcher.account_policies()? {
                    let email = switcher.account_email(&num)?;
                    let marker = if fallbacks.contains(&num) {
                        p.accent("fallback")
                    } else {
                        p.dimmed("primary")
                    };
                    self.out(&format!("  Account-{num}  {email}  {marker}"));
                }
                self.out(&p.dimmed("Read by: cswap auto and cswap switch"));
            }
            FallbackAction::Set { account } => switcher.set_account_fallback(account, true)?,
            FallbackAction::Unset { account } => switcher.set_account_fallback(account, false)?,
            FallbackAction::Report { json, reset } => {
                return self.fallback_report(&switcher, *json, *reset);
            }
        }
        Ok(0)
    }

    /// `cswap fallback --report [--reset] [--json]`: time on fallback
    /// accounts from the switch history ([`cswap_core::switch_history`]).
    fn fallback_report(&self, switcher: &Switcher, json: bool, reset: bool) -> CmdResult {
        let now = cswap_core::oauth::epoch_secs(self.ctx.env.clock.now());
        if reset {
            switch_history::reset(&self.ctx.env, &switcher.backup_dir, now)?;
        }
        let fallbacks = switcher.fallback_account_numbers()?;
        let active = switcher.current_account_number()?;
        let report = switcher.fallback_report_over(active.as_deref(), &fallbacks);
        if json {
            self.out(&pyjson::dumps_indent2(&switch_history::report_json(
                &report, now, &fallbacks,
            )));
            return Ok(0);
        }
        let p = self.p();
        let span = |s: f64| cswap_core::oauth::format_countdown(s);
        let at = |ts: f64| {
            let dt = chrono::DateTime::from_timestamp(ts as i64, 0).unwrap_or_default();
            let now_dt = chrono::DateTime::from_timestamp(now as i64, 0).unwrap_or_default();
            cswap_core::oauth::reset_clock_string(dt, now_dt)
        };
        let entries = |n: usize| {
            if n == 1 {
                "1 entry".to_owned()
            } else {
                format!("{n} entries")
            }
        };
        if reset {
            self.out(&p.dimmed("Fallback report reset."));
        }
        self.out(&p.bolded("Fallback usage:"));
        if fallbacks.is_empty() {
            self.out(
                &p.dimmed(
                    "  No account is marked fallback (cswap fallback <num|email> marks one).",
                ),
            );
        }
        let now_line = match &report.active_account {
            Some(num) => {
                let who = format!("Account-{num} ({})", switcher.account_email(num)?);
                match report.current_stint_seconds(now) {
                    Some(s) => format!("on {} for {}", p.accent(&who), span(s)),
                    None => format!("on {} (start not recorded)", p.accent(&who)),
                }
            }
            None => p.dimmed("not on a fallback account"),
        };
        self.out(&format!("  Now:          {now_line}"));
        self.out(&format!("  Today:        {}", span(report.today_seconds)));
        self.out(&format!(
            "  Last 7 days:  {} in {}",
            span(report.last7d_seconds),
            entries(report.entries7d)
        ));
        let since = match report.reset_at {
            Some(r) => format!("Since {}:", at(r)),
            None => "Recorded:".to_owned(),
        };
        self.out(&format!(
            "  {since:<14}{} in {}",
            span(report.since_reset_seconds),
            entries(report.entries_since_reset)
        ));
        match &report.last_entry {
            Some(e) => {
                let from = e
                    .from
                    .as_deref()
                    .map_or("(none)".to_owned(), |n| format!("Account-{n}"));
                self.out(&format!(
                    "  Last entry:   {}  {from} -> Account-{} ({})  {}",
                    at(e.ts),
                    e.to,
                    e.to_email,
                    e.trigger
                ));
                if let Some(detail) = &e.detail {
                    self.out(&format!("                {}", p.dimmed(detail)));
                }
            }
            None => self.out(&format!("  Last entry:   {}", p.dimmed("none recorded"))),
        }
        Ok(0)
    }

    /// `cswap current [--json] [--field F]`: the account Claude Code is
    /// signed in as, for scripts.
    ///
    /// Reads `sequence.json` and one read of Claude Code's config, nothing
    /// else: no network, no cswap or Claude Code lock, no migration (the
    /// switcher is opened with [`Switcher::at`], not [`Switcher::new`]), no
    /// log file. A shell prompt can call it on every line.
    fn current(&self, json: bool, field: Option<CurrentField>) -> CmdResult {
        let env = &self.ctx.env;
        let switcher = Switcher::at(
            env.clone(),
            self.console.clone(),
            false,
            cswap_core::paths::backup_root(env),
        );
        let config = switcher
            .read_json(&switcher.claude_config_path())
            .unwrap_or_default();
        let account = config
            .get("oauthAccount")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let text = |k: &str| {
            account
                .get(k)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let email = text("emailAddress");
        if email.is_empty() {
            return Err(CommandError {
                type_name: "NoActiveAccountError",
                message: "No active Claude account".into(),
            });
        }
        let live_org_uuid = text("organizationUuid");
        let data = switcher.get_sequence_data()?.unwrap_or_default();
        let slot = Switcher::find_account_slot(&data, &email, &live_org_uuid);
        let record = slot.as_ref().and_then(|n| {
            data.get("accounts")
                .and_then(|a| a.get(n))
                .and_then(Value::as_object)
        });
        let stored = |k: &str| {
            record
                .and_then(|r| r.get(k))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let alias = stored("alias");
        let org_name = match record {
            Some(_) => stored("organizationName"),
            None => text("organizationName"),
        };
        let fallback = slot
            .as_deref()
            .is_some_and(|n| Switcher::fallback_from_data(&data, n));
        let number = slot.as_deref().and_then(|n| n.parse::<i64>().ok());
        if json {
            self.out(&pyjson::dumps_indent2(&json!({
                "schemaVersion": cswap_core::json_output::SCHEMA_VERSION,
                "number": number,
                "email": email,
                "alias": (!alias.is_empty()).then_some(alias.as_str()),
                "organizationName": org_name,
                "organizationUuid": live_org_uuid,
                "fallback": fallback,
                "managed": slot.is_some(),
            })));
            return Ok(0);
        }
        let line = match field {
            Some(CurrentField::Number) => slot.clone().unwrap_or_default(),
            Some(CurrentField::Email) => email,
            Some(CurrentField::Alias) => alias,
            Some(CurrentField::Org) => org_name,
            Some(CurrentField::OrgUuid) => live_org_uuid,
            None => match &slot {
                Some(n) if !alias.is_empty() => format!("{n} {email} ({alias})"),
                Some(n) => format!("{n} {email}"),
                None => email,
            },
        };
        self.out(&line);
        Ok(0)
    }

    /// `cswap swap A B`: exchange two accounts' slot numbers.
    fn swap(&self, first: &str, second: &str) -> CmdResult {
        let switcher = self.switcher(false)?;
        if let Some(code) = self.refuse_root(&switcher) {
            return Ok(code);
        }
        let (a, b) = switcher.swap_accounts(first, second)?;
        self.out(&format!(
            "{} Account {a} and Account {b}:",
            self.p().accent("Swapped")
        ));
        self.print_pair(&switcher, &a, &b)?;
        Ok(0)
    }

    /// `cswap move ACCOUNT SLOT`: relocate to an empty slot, or swap with the
    /// account in an occupied one.
    fn move_account(&self, account: &str, slot: &str) -> CmdResult {
        let switcher = self.switcher(false)?;
        if let Some(code) = self.refuse_root(&switcher) {
            return Ok(code);
        }
        let (src, target, swapped) = switcher.move_account(account, slot)?;
        let p = self.p();
        if src == target {
            let email = switcher.account_email(&target)?;
            self.out(&format!(
                "{} slot {target}: {email}",
                p.dimmed("Already in")
            ));
        } else if swapped {
            self.out(&format!(
                "{} Account {src} and Account {target}:",
                p.accent("Swapped")
            ));
            self.print_pair(&switcher, &src, &target)?;
        } else {
            let email = switcher.account_email(&target)?;
            self.out(&format!("{} {email} to slot {target}", p.accent("Moved")));
        }
        Ok(0)
    }

    /// The two slots of a swap, in numeric order, with their emails.
    fn print_pair(&self, switcher: &Switcher, a: &str, b: &str) -> Result<(), CommandError> {
        let mut nums = [a, b];
        nums.sort_by_key(|n| n.parse::<i64>().unwrap_or(i64::MAX));
        for num in nums {
            self.out(&format!("  {num}: {}", switcher.account_email(num)?));
        }
        Ok(())
    }
}

/// Python's `str(value or default)` for a JSON field.
fn py_or(value: Option<&Value>, default: &str) -> String {
    match value {
        None | Some(Value::Null) => default.to_string(),
        Some(Value::Bool(false)) => default.to_string(),
        Some(Value::String(s)) if s.is_empty() => default.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => default.to_string(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Array(a)) if a.is_empty() => default.to_string(),
        Some(Value::Object(o)) if o.is_empty() => default.to_string(),
        Some(other) => pyjson::repr(other),
    }
}
