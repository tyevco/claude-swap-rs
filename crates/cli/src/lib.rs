//! `cswap` / `claude-swap`: the command line. Parses input and renders output;
//! account logic lives in `cswap-core`.
//!
//! Ports `cli.py`'s entry point: [`parse`] holds the parsers, [`commands`] the
//! command behaviour, [`logging`] `logging_config.py`.
//!
//! What `main()` does around a command:
//!
//! - Colour follows `NO_COLOR` / `FORCE_COLOR` / whether stdout is a terminal,
//!   and the palette follows `ui.theme`.
//! - A handled failure (a `ClaudeSwitchError` in the Python) prints
//!   `Error: <message>` in red on stderr and exits 1. With `--json` the
//!   `{"schemaVersion": 1, "error": {"type", "message"}}` envelope goes to
//!   stdout instead, so stdout stays parseable (`auto --json` writes JSON
//!   Lines, so its envelope is compact). A usage error exits 2.
//! - After a command of the main parser succeeds, the passive update hint is
//!   printed muted on stderr (never after `--json`, `purge` or `upgrade`, or
//!   with `updates.check` off). The verbs with their own parser (`config`,
//!   `map`, `alias`, ...) return before it, as in the Python.
//!
//! Every machine read goes through [`Context`]: the [`Env`], where output goes
//! ([`Console`]), which streams are terminals, the effective uid's root-ness
//! and the working directory. The binaries build it from the process
//! ([`Context::from_process`]); tests build one over a sandboxed `Env` and a
//! captured console.

pub mod app;
pub mod auto;
pub mod commands;
pub mod logging;
pub mod parse;
mod service;
mod signals;
mod upgrade;

use std::ffi::OsStr;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use cswap_core::printer::{Printer, detect_color_support};
use cswap_core::settings::load_ui_settings;
use cswap_core::switcher::Console;
use cswap_core::{Env, pyjson, update_check};

use parse::Command;

/// The running build's version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// A handled command failure (the Python's `ClaudeSwitchError`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandError {
    /// The `error.type` of the JSON envelope: the Python exception class name.
    pub type_name: &'static str,
    pub message: String,
}

impl From<cswap_core::Error> for CommandError {
    fn from(err: cswap_core::Error) -> Self {
        use cswap_core::Error as E;
        let type_name = match &err {
            E::Migration(_) => "MigrationError",
            E::Demo(_) => "DemoError",
            E::OutsideSandbox(_) => "SandboxError",
            E::Lock(_) => "LockError",
            E::ClaudeCodeLockTimeout(_) => "ClaudeCodeLockTimeout",
            E::Keychain(_) | E::KeychainBackedOff(_) => "KeychainError",
            E::KeychainTimeout(_) => "KeychainTimeout",
            E::Credential(_) => "CredentialError",
            E::CredentialRead(_) => "CredentialReadError",
            E::CredentialWrite(_) => "CredentialWriteError",
            E::Config(_) => "ConfigError",
            E::AccountNotFound(_) => "AccountNotFoundError",
            E::Validation(_) => "ValidationError",
            E::InvalidValue(_) => "ValueError",
            E::Session(_) => "SessionError",
            E::Switch(_) => "SwitchError",
            E::SignIn(_) => "SignInError",
            E::Transfer(_) => "TransferError",
            E::Service(_) => "ServiceError",
            E::Io(_) => "OSError",
        };
        CommandError {
            type_name,
            message: err.to_string(),
        }
    }
}

/// How the CLI asks for the passive update hint: `(env, what ran, version,
/// running executable)`. The binaries use [`update_check::passive_notice`].
pub type UpdateNotice = fn(&Env, update_check::Invocation, &str, Option<&Path>) -> Option<String>;

/// Everything a run reads from the machine.
pub struct Context {
    pub env: Env,
    /// Where output goes. Its printer is replaced per run by the colour and
    /// theme decision.
    pub console: Console,
    /// The command name shown in usage and help ([`prog_name`]).
    pub prog: String,
    pub stdin_tty: bool,
    pub stdout_tty: bool,
    pub stderr_tty: bool,
    /// The effective uid is 0 (always false on Windows).
    pub is_root: bool,
    /// The working directory: what `map`/`unmap` act on by default, and what
    /// a relative path is taken against.
    pub cwd: PathBuf,
    /// The running executable (for the Homebrew-aware upgrade hint).
    pub exe: Option<PathBuf>,
    /// Install the process-wide logger. Only the binaries do; a process has
    /// one logger and tests capture theirs.
    pub install_logger: bool,
    pub update_notice: UpdateNotice,
    /// Turn Ctrl-C and SIGTERM into a clean stop of `cswap auto`. Only the
    /// binaries do; a process has one set of signal handlers.
    pub handle_signals: bool,
    /// Builds the engine `cswap auto` runs ([`auto::real_engine`]).
    pub auto_engine: auto::EngineFactory,
    /// Starts the tray app for `tui`, `watch` and `menubar` ([`app::launch_tray`]).
    pub launch_app: app::AppLauncher,
    /// Runs launchctl / systemctl / schtasks for `cswap service` and the
    /// upgrade's service restart. The real runner refuses a sandboxed `Env`.
    pub service_runner: std::sync::Arc<dyn cswap_core::service::Runner>,
}

impl Context {
    /// A context over `env` and `console` with no terminals, not root, the
    /// home directory as working directory, no logger or signal handlers
    /// installed, the real update check and auto-switch engine, and no tray
    /// app launches (a test must never start a real app).
    pub fn new(env: Env, console: Console, prog: &str) -> Self {
        Context {
            cwd: env.home.clone(),
            console,
            prog: prog.to_string(),
            stdin_tty: false,
            stdout_tty: false,
            stderr_tty: false,
            is_root: false,
            exe: None,
            install_logger: false,
            update_notice: update_check::passive_notice,
            handle_signals: false,
            auto_engine: auto::real_engine,
            launch_app: app::no_launch,
            service_runner: std::sync::Arc::new(cswap_core::service::SystemRunner::new(&env)),
            env,
        }
    }

    /// The `demo` feature's context: the real standard streams over
    /// [`cswap_core::demo`]'s sandboxed store, seeded with fictional
    /// accounts, rooted at `root`. No logger, update check, app launch or
    /// service manager: nothing outside `root` is read or written.
    #[cfg(feature = "demo")]
    pub fn demo(prog: &str, root: &Path) -> Self {
        let env = cswap_core::demo::env(root);
        let (quiet, _, _) = Console::captured(Printer::default());
        let switcher = cswap_core::switcher::Switcher::new(env.clone(), quiet, false)
            .expect("demo: open the sandboxed store");
        cswap_core::demo::seed(&switcher).expect("demo: seed the sandboxed store");
        cswap_core::demo::refresh_readings(&switcher).expect("demo: canned readings");
        Context {
            console: Console::stdio(Printer::default()),
            prog: prog.to_string(),
            stdin_tty: std::io::stdin().is_terminal(),
            stdout_tty: std::io::stdout().is_terminal(),
            stderr_tty: std::io::stderr().is_terminal(),
            is_root: false,
            cwd: env.home.clone(),
            exe: None,
            install_logger: false,
            update_notice: |_, _, _, _| None,
            handle_signals: true,
            auto_engine: auto::real_engine,
            launch_app: app::no_launch,
            service_runner: std::sync::Arc::new(cswap_core::service::SystemRunner::new(&env)),
            env,
        }
    }

    /// The real process: its environment, standard streams, uid and
    /// working directory.
    pub fn from_process(prog: &str) -> Self {
        let env = Env::from_process();
        let cwd = std::env::current_dir().unwrap_or_else(|_| env.home.clone());
        Context {
            console: Console::stdio(Printer::default()),
            prog: prog.to_string(),
            stdin_tty: std::io::stdin().is_terminal(),
            stdout_tty: std::io::stdout().is_terminal(),
            stderr_tty: std::io::stderr().is_terminal(),
            is_root: effective_uid_is_root(),
            cwd,
            exe: std::env::current_exe().ok(),
            install_logger: true,
            update_notice: update_check::passive_notice,
            handle_signals: true,
            auto_engine: auto::real_engine,
            launch_app: app::launch_tray,
            service_runner: std::sync::Arc::new(cswap_core::service::SystemRunner::new(&env)),
            env,
        }
    }
}

#[cfg(unix)]
fn effective_uid_is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

#[cfg(not(unix))]
fn effective_uid_is_root() -> bool {
    false
}

/// The command name shown in usage and help (`_prog_name()`).
///
/// The basename of argv[0] without a `.exe`/`.pyw`/`.py` extension, so an
/// installed shim shows as the bare command the user typed; `cswap` when that
/// leaves nothing useful.
pub fn prog_name(argv0: Option<&OsStr>) -> String {
    let name = argv0
        .and_then(|a| Path::new(a).file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lower = name.to_lowercase();
    let stem = [".exe", ".pyw", ".py"]
        .iter()
        .find(|ext| lower.ends_with(*ext))
        .map(|ext| name[..name.len() - ext.len()].to_string())
        .unwrap_or(name);
    if stem.is_empty() || ["__main__", "python", "python3", "py"].contains(&stem.as_str()) {
        "cswap".to_string()
    } else {
        stem
    }
}

/// The printer for this run: colour per [`detect_color_support`], palette
/// per `ui.theme`.
///
/// `light` and `dark` name a palette. `auto` asks the terminal for its
/// background in the Python (an OSC query, skipped for `run`, `--json` and
/// colourless output); that probe is not ported, so `auto` is the dark
/// palette, which is what the Python falls back to when the probe is skipped.
fn run_printer(env: &Env, stdout_tty: bool) -> Printer {
    let color = detect_color_support(env, stdout_tty);
    let printer = Printer {
        color,
        ..Printer::default()
    };
    if !color {
        return printer;
    }
    let theme = load_ui_settings(&cswap_core::paths::backup_root(env)).theme;
    printer.with_theme(&theme)
}

/// Write text that already ends in a newline (a parser's help or error).
fn emit(text: &str, line: impl Fn(&str)) {
    if text.is_empty() {
        return;
    }
    line(text.strip_suffix('\n').unwrap_or(text));
}

/// Run one command: everything `main()` does. Returns the exit code.
pub fn execute(ctx: &Context, argv: &[String]) -> u8 {
    let invocation = match parse::parse(argv, &ctx.prog, ctx.stdin_tty && ctx.stdout_tty) {
        Ok(invocation) => invocation,
        Err(exit) => {
            emit(&exit.stdout, |l| ctx.console.line(l));
            emit(&exit.stderr, |l| ctx.console.err_line(l));
            return exit.code;
        }
    };
    let mut console = ctx.console.clone();
    console.printer = run_printer(&ctx.env, ctx.stdout_tty);
    let run = commands::Run {
        ctx,
        console: &console,
        command: &invocation.command,
        debug: invocation.debug,
    };
    match run.dispatch() {
        Ok(code) => code,
        Err(err) => render_error(&console, &invocation.command, &err),
    }
}

/// A handled error: the JSON envelope on stdout in JSON mode (stdout stays
/// parseable), otherwise `Error: <message>` in red on stderr; exit 1. `auto
/// --json` writes JSON Lines, so its envelope is compact; the others are
/// indented.
fn render_error(console: &Console, command: &Command, err: &CommandError) -> u8 {
    if command.json() {
        let envelope = cswap_core::json_output::error_envelope(err.type_name, &err.message);
        let text = if matches!(command, Command::Auto(_)) {
            pyjson::dumps(&envelope)
        } else {
            pyjson::dumps_indent2(&envelope)
        };
        console.line(&text);
    } else {
        console.err_line(&console.printer.reddened(&format!("Error: {}", err.message)));
    }
    1
}

/// Entry point shared by the `cswap` and `claude-swap` binaries.
pub fn run() -> ExitCode {
    let mut args = std::env::args_os();
    let prog = prog_name(args.next().as_deref());
    let argv: Vec<String> = args.map(|a| a.to_string_lossy().into_owned()).collect();
    // A demo build never opens the real store: each run seeds a fresh
    // temporary one (its Keychain is in memory, so it cannot outlive the run).
    #[cfg(feature = "demo")]
    let (_demo_tmp, ctx) = {
        let tmp = tempfile::tempdir().expect("demo: temporary root");
        let ctx = Context::demo(&prog, tmp.path());
        (tmp, ctx)
    };
    #[cfg(not(feature = "demo"))]
    let ctx = Context::from_process(&prog);
    let code = execute(&ctx, &argv);
    let _ = std::io::stdout().flush();
    ExitCode::from(code)
}
