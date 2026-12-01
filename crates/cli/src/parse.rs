//! Argument parsing. Ports the parsing half of `cli.py`: `main()`'s flag parser,
//! the subcommand rewrite, and the pre-dispatched parsers of `run`, `auto`,
//! `config`, `map`, `unmap`, `unclaimed`, `alias`, `threshold`, `priority`,
//! `swap` and `move`, plus `fallback`, modelled on `priority`, and `current`
//! (Rust only, for scripts).
//!
//! The Python builds these with argparse, and its surface is the contract:
//!
//! - Short verbs (`cswap list`) are rewritten into hidden legacy flags
//!   (`--list`) before the main parser sees them ([`translate_subcommand`]), so
//!   the `--flag` spellings keep parsing. Exactly one of them may be given.
//! - The eleven verbs above are dispatched on the first argument only, each to
//!   its own parser (`cswap --debug run 2` is not `run`; `cswap run 2 --debug`
//!   is).
//! - Bare `cswap` with stdin and stdout both terminals opens the dashboard;
//!   otherwise it is the usage error "no command given".
//! - Long options may be abbreviated to any unambiguous prefix (argparse's
//!   `allow_abbrev`), a repeated option takes its last value, and options and
//!   positionals interleave freely.
//! - Usage errors print `usage: ...` and `<prog>: error: <message>` on stderr
//!   and exit 2; `--help` prints the parser's help on stdout and exits 0.
//!
//! clap does the tokenizing and matching. Errors are re-rendered in argparse's
//! words (measured against argparse on Python 3.14): unknown arguments are all
//! collected and reported together as "unrecognized arguments", a conflict
//! names the later flag first ("argument --status: not allowed with argument
//! --list"), and a bad value is "invalid choice" / "invalid int value" /
//! "invalid float value". Help text is argparse's own output at 80 columns,
//! captured from the Python into `help/`, so it matches line for line.
//!
//! Values whose checks live in account logic stay strings here: a threshold's
//! range and a priority's tier are validated where they are written, and
//! `auto`'s `--threshold`/`--interval` and friends are clamped by
//! `settings::merged_with_cli`, never rejected by the parser.

use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Arg, ArgAction, ArgGroup, ArgMatches, Command as Clap};
use cswap_core::settings::{AUTOSWITCH_STRATEGIES, CliOverrides};

/// Memorable verbs and the legacy flag each expands to (`_SUBCOMMAND_FLAGS`).
///
/// `switch` is special-cased in [`translate_subcommand`], and the verbs with
/// their own parser are not listed.
pub const SUBCOMMAND_FLAGS: &[(&str, &str)] = &[
    ("help", "--help"),
    ("list", "--list"),
    ("ls", "--list"),
    ("status", "--status"),
    ("add", "--add-account"),
    ("login", "--login"),
    ("add-token", "--add-token"),
    ("remove", "--remove-account"),
    ("rm", "--remove-account"),
    ("disable", "--disable-account"),
    ("enable", "--enable-account"),
    ("export", "--export"),
    ("import", "--import"),
    ("import-usage", "--import-usage"),
    ("purge", "--purge"),
    ("upgrade", "--upgrade"),
    ("update", "--upgrade"),
    ("tui", "--tui"),
    ("watch", "--watch"),
    ("menubar", "--menubar"),
];

/// Verbs dispatched to their own parser, on the first argument only.
const OWN_PARSER_VERBS: &[&str] = &[
    "run",
    "auto",
    "config",
    "map",
    "unmap",
    "unclaimed",
    "alias",
    "threshold",
    "priority",
    "fallback",
    "swap",
    "move",
    "service",
    "current",
];

/// Rewrite a leading memorable verb into the equivalent legacy flag argv.
///
/// Fires only when the first token is a known verb, so the `--flag` interface
/// is untouched. Tokens after the verb pass through verbatim. Bare `switch`
/// rotates; `switch <target>` (a next token not starting with `-`) jumps.
pub fn translate_subcommand(argv: &[String]) -> Vec<String> {
    let Some((verb, rest)) = argv.split_first() else {
        return Vec::new();
    };
    let with = |flag: &str| {
        let mut out = vec![flag.to_string()];
        out.extend(rest.iter().cloned());
        out
    };
    if verb == "switch" {
        return match rest.first() {
            Some(target) if !target.starts_with('-') => with("--switch-to"),
            _ => with("--switch"),
        };
    }
    match SUBCOMMAND_FLAGS.iter().find(|(v, _)| v == verb) {
        Some((_, flag)) => with(flag),
        None => argv.to_vec(),
    }
}

/// A parsed command line: the command and the `--debug` flag every parser takes.
#[derive(Debug, Clone, PartialEq)]
pub struct Invocation {
    pub debug: bool,
    pub command: Command,
}

/// `switch --strategy`: how bare `switch` picks its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchStrategy {
    Best,
    NextAvailable,
}

/// `threshold`, `priority` and `alias`: list, set one account's value, or
/// clear it. The value is the raw argument; its validation is the setter's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountSetting {
    List,
    Set { account: String, value: String },
    Unset { account: String },
}

/// `fallback`: list fallback accounts, mark one, clear its mark, or report
/// the time spent on them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FallbackAction {
    List,
    Set {
        account: String,
    },
    Unset {
        account: String,
    },
    /// `--report [--reset] [--json]`.
    Report {
        json: bool,
        reset: bool,
    },
}

/// `cswap current --field`: the one value to print.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurrentField {
    Number,
    Email,
    Alias,
    Org,
    OrgUuid,
}

/// The `--field` choices, as typed.
pub const CURRENT_FIELDS: &[&str] = &["number", "email", "alias", "org", "org-uuid"];

/// `cswap run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunArgs {
    /// `None`: use the current directory's mapping.
    pub account: Option<String>,
    pub no_share: bool,
    /// `None` when neither `--share-history` nor `--no-share-history` was
    /// given: `run.shareHistory` decides, and the session code reads it.
    pub share_history: Option<bool>,
    pub require_session: bool,
    /// Everything after the first `--`, forwarded to claude verbatim.
    pub claude_args: Vec<String>,
}

/// `cswap auto`. The overrides are applied by `settings::merged_with_cli`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AutoArgs {
    pub once: bool,
    pub json: bool,
    pub dry_run: bool,
    pub interval: Option<f64>,
    pub threshold: Option<f64>,
    pub weekly_threshold: Option<f64>,
    pub cooldown: Option<f64>,
    pub model: Option<String>,
    pub include_api_key_accounts: Option<bool>,
    /// One of `settings::AUTOSWITCH_STRATEGIES`.
    pub strategy: Option<String>,
}

impl AutoArgs {
    /// The settings overrides these flags carry.
    pub fn overrides(&self) -> CliOverrides {
        CliOverrides {
            threshold: self.threshold,
            weekly_threshold: self.weekly_threshold,
            interval: self.interval,
            cooldown: self.cooldown,
            include_api_key_accounts: self.include_api_key_accounts,
            model: self.model.clone(),
            strategy: self.strategy.clone(),
        }
    }
}

/// `cswap config <action>`; no action is `List`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigAction {
    List,
    Get { key: String },
    Set { key: String, value: String },
    Unset { key: String },
    Path,
}

/// `cswap service <action>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceAction {
    Install,
    Uninstall,
    Start,
    Stop,
    Restart,
    Status,
}

/// The actions, as typed.
pub const SERVICE_ACTIONS: &[&str] =
    &["install", "uninstall", "start", "stop", "restart", "status"];

impl ServiceAction {
    pub fn as_str(self) -> &'static str {
        match self {
            ServiceAction::Install => "install",
            ServiceAction::Uninstall => "uninstall",
            ServiceAction::Start => "start",
            ServiceAction::Stop => "stop",
            ServiceAction::Restart => "restart",
            ServiceAction::Status => "status",
        }
    }
}

/// What `cswap menubar` does with the launchd service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenubarAction {
    /// Plain `menubar`: make sure the service runs.
    Start,
    InstallService,
    UninstallService,
    ServiceStatus,
    Foreground,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    List {
        json: bool,
        token_status: bool,
    },
    Status {
        json: bool,
    },
    /// Bare `switch`: rotate, or pick by quota with a strategy.
    Switch {
        strategy: Option<SwitchStrategy>,
        /// Only with a strategy.
        model: Option<String>,
        json: bool,
    },
    /// `switch <num|email>`.
    SwitchTo {
        target: String,
        force: bool,
        json: bool,
    },
    Add {
        slot: Option<i64>,
        alias: Option<String>,
    },
    Login {
        /// `None`: sign in to another account.
        account: Option<String>,
        email: Option<String>,
        sso: bool,
        browser: bool,
        alias: Option<String>,
    },
    AddToken {
        /// `None`: prompt for it. `-` reads it from stdin.
        token: Option<String>,
        email: Option<String>,
        slot: Option<i64>,
    },
    Remove {
        account: String,
    },
    Disable {
        account: String,
    },
    Enable {
        account: String,
    },
    Threshold(AccountSetting),
    Priority(AccountSetting),
    Fallback(FallbackAction),
    Alias(AccountSetting),
    Run(RunArgs),
    Map {
        /// `None`: list the mappings.
        account: Option<String>,
        /// `None`: the current directory.
        path: Option<String>,
    },
    Unmap {
        path: Option<String>,
    },
    Unclaimed {
        /// `None`: list the entries.
        purge: Option<String>,
    },
    Swap {
        first: String,
        second: String,
    },
    Move {
        account: String,
        slot: String,
    },
    Auto(AutoArgs),
    Config {
        json: bool,
        action: ConfigAction,
    },
    Export {
        path: String,
        account: Option<String>,
        full: bool,
    },
    Import {
        path: String,
        force: bool,
    },
    ImportUsage {
        path: String,
        hold: Option<f64>,
    },
    Tui,
    Watch,
    Menubar {
        action: MenubarAction,
        auto_switch: Option<bool>,
    },
    Upgrade,
    Purge,
    /// `cswap service <action>`: the auto-switch background service.
    Service {
        action: ServiceAction,
        json: bool,
    },
    /// `cswap current [--json] [--field F]`: the active account, for scripts.
    Current {
        json: bool,
        field: Option<CurrentField>,
    },
}

impl Command {
    /// The verb, as a user types it.
    pub fn verb(&self) -> &'static str {
        match self {
            Command::List { .. } => "list",
            Command::Status { .. } => "status",
            Command::Switch { .. } | Command::SwitchTo { .. } => "switch",
            Command::Add { .. } => "add",
            Command::Login { .. } => "login",
            Command::AddToken { .. } => "add-token",
            Command::Remove { .. } => "remove",
            Command::Disable { .. } => "disable",
            Command::Enable { .. } => "enable",
            Command::Threshold(_) => "threshold",
            Command::Priority(_) => "priority",
            Command::Fallback(_) => "fallback",
            Command::Alias(_) => "alias",
            Command::Run(_) => "run",
            Command::Map { .. } => "map",
            Command::Unmap { .. } => "unmap",
            Command::Unclaimed { .. } => "unclaimed",
            Command::Swap { .. } => "swap",
            Command::Move { .. } => "move",
            Command::Auto(_) => "auto",
            Command::Config { .. } => "config",
            Command::Export { .. } => "export",
            Command::Import { .. } => "import",
            Command::ImportUsage { .. } => "import-usage",
            Command::Tui => "tui",
            Command::Watch => "watch",
            Command::Menubar { .. } => "menubar",
            Command::Upgrade => "upgrade",
            Command::Purge => "purge",
            Command::Service { .. } => "service",
            Command::Current { .. } => "current",
        }
    }

    /// Whether a handled error is reported as a JSON envelope on stdout.
    pub fn json(&self) -> bool {
        match self {
            Command::List { json, .. }
            | Command::Status { json }
            | Command::Switch { json, .. }
            | Command::SwitchTo { json, .. }
            | Command::Config { json, .. }
            | Command::Service { json, .. }
            | Command::Current { json, .. }
            | Command::Fallback(FallbackAction::Report { json, .. }) => *json,
            Command::Auto(args) => args.json,
            _ => false,
        }
    }
}

/// A parse that ends the process: help, version, or a usage error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseExit {
    pub code: u8,
    pub stdout: String,
    pub stderr: String,
}

/// Parse `argv` (the arguments after the program name).
///
/// `prog` is the name shown in usage and errors (see `prog_name`).
/// `interactive` is whether stdin and stdout are both terminals; only then does
/// a bare `cswap` open the dashboard.
pub fn parse(argv: &[String], prog: &str, interactive: bool) -> Result<Invocation, ParseExit> {
    if let Some(verb) = argv.first()
        && OWN_PARSER_VERBS.contains(&verb.as_str())
    {
        let rest = &argv[1..];
        return match verb.as_str() {
            "run" => parse_run(rest, prog),
            "auto" => parse_auto(rest),
            "config" => parse_config(rest),
            "map" => parse_map(rest),
            "unmap" => parse_unmap(rest),
            "unclaimed" => parse_unclaimed(rest, prog),
            "alias" => parse_alias(rest),
            "threshold" => parse_threshold(rest),
            "priority" => parse_priority(rest),
            "fallback" => parse_fallback(rest),
            "swap" => parse_swap(rest, prog),
            "move" => parse_move(rest, prog),
            "service" => parse_service(rest),
            "current" => parse_current(rest),
            _ => unreachable!("every verb in OWN_PARSER_VERBS has a parser"),
        };
    }
    if argv.is_empty() && interactive {
        return parse_main(&["--tui".to_string()], prog);
    }
    parse_main(&translate_subcommand(argv), prog)
}

// ---------------------------------------------------------------------------
// Help text

const MAIN_TEMPLATE: &str = include_str!("help/main.template.txt");
const MAIN_CLAUDE_SWAP: &str = include_str!("help/main.claude-swap.txt");
const RUN_TEMPLATE: &str = include_str!("help/run.template.txt");
const RUN_CLAUDE_SWAP: &str = include_str!("help/run.claude-swap.txt");
const UNCLAIMED_TEMPLATE: &str = include_str!("help/unclaimed.template.txt");
const UNCLAIMED_CLAUDE_SWAP: &str = include_str!("help/unclaimed.claude-swap.txt");
const SWAP_TEMPLATE: &str = include_str!("help/swap.template.txt");
const SWAP_CLAUDE_SWAP: &str = include_str!("help/swap.claude-swap.txt");
const MOVE_TEMPLATE: &str = include_str!("help/move.template.txt");
const MOVE_CLAUDE_SWAP: &str = include_str!("help/move.claude-swap.txt");
const AUTO_HELP: &str = include_str!("help/auto.txt");
const CONFIG_HELP: &str = include_str!("help/config.txt");
const CONFIG_LIST_HELP: &str = include_str!("help/config_list.txt");
const CONFIG_GET_HELP: &str = include_str!("help/config_get.txt");
const CONFIG_SET_HELP: &str = include_str!("help/config_set.txt");
const CONFIG_UNSET_HELP: &str = include_str!("help/config_unset.txt");
const CONFIG_PATH_HELP: &str = include_str!("help/config_path.txt");
const MAP_HELP: &str = include_str!("help/map.txt");
const UNMAP_HELP: &str = include_str!("help/unmap.txt");
const ALIAS_HELP: &str = include_str!("help/alias.txt");
const THRESHOLD_HELP: &str = include_str!("help/threshold.txt");
const PRIORITY_HELP: &str = include_str!("help/priority.txt");
const FALLBACK_HELP: &str = include_str!("help/fallback.txt");
const SERVICE_HELP: &str = include_str!("help/service.txt");
const CURRENT_HELP: &str = include_str!("help/current.txt");

/// The placeholder program name in the `*.template.txt` help files. It is five
/// characters, like `cswap`, so argparse wrapped the usage lines as for `cswap`;
/// `claude-swap` has its own captures because its usage lines wrap differently.
const PROG_PLACEHOLDER: &str = "QQQQQ";

/// Help for a parser whose program name follows the binary's (`_prog_name()`).
/// The main help text (`cswap help`) for `prog`.
pub fn main_help(prog: &str) -> String {
    prog_help(MAIN_TEMPLATE, MAIN_CLAUDE_SWAP, prog)
}

fn prog_help(template: &str, claude_swap: &str, prog: &str) -> String {
    if prog == "claude-swap" {
        claude_swap.to_string()
    } else {
        template.replace(PROG_PLACEHOLDER, prog)
    }
}

// ---------------------------------------------------------------------------
// One argparse-like parser over a clap command

struct Parser {
    /// argparse's `prog`: what follows `usage:` and precedes `: error:`.
    prog: String,
    help: String,
    cmd: Clap,
}

/// The matches of a parse, and the arguments clap did not recognise.
struct Matched {
    matches: ArgMatches,
    unknown: Vec<String>,
}

impl Parser {
    fn new(prog: impl Into<String>, help: impl Into<String>, cmd: Clap) -> Self {
        Parser {
            prog: prog.into(),
            help: help.into(),
            cmd,
        }
    }

    /// The usage block of the help, which argparse also prints above an error.
    fn usage(&self) -> &str {
        self.help.split("\n\n").next().unwrap_or("")
    }

    fn error(&self, message: &str) -> ParseExit {
        ParseExit {
            code: 2,
            stdout: String::new(),
            stderr: format!("{}\n{}: error: {}\n", self.usage(), self.prog, message),
        }
    }

    fn help_exit(&self) -> ParseExit {
        ParseExit {
            code: 0,
            stdout: self.help.clone(),
            stderr: String::new(),
        }
    }

    /// Parse, failing on any unrecognised argument.
    fn parse(&self, argv: &[String]) -> Result<ArgMatches, ParseExit> {
        let matched = self.parse_known(argv)?;
        self.reject_unknown(&matched.unknown)?;
        Ok(matched.matches)
    }

    fn reject_unknown(&self, unknown: &[String]) -> Result<(), ParseExit> {
        if unknown.is_empty() {
            Ok(())
        } else {
            Err(self.error(&format!("unrecognized arguments: {}", unknown.join(" "))))
        }
    }

    /// argparse's `parse_known_args`: unrecognised arguments are collected in
    /// argv order instead of failing the parse, so they can be reported
    /// together (and by the top-level parser, for `config`'s actions).
    fn parse_known(&self, argv: &[String]) -> Result<Matched, ParseExit> {
        self.check_ambiguous(argv)?;
        let mut work: Vec<(usize, String)> = argv.iter().cloned().enumerate().collect();
        let mut unknown: Vec<(usize, String)> = Vec::new();
        loop {
            let tokens = work.iter().map(|(_, t)| t.clone());
            match self.cmd.clone().try_get_matches_from(tokens) {
                Ok(matches) => {
                    unknown.sort();
                    return Ok(Matched {
                        matches,
                        unknown: unknown.into_iter().map(|(_, t)| t).collect(),
                    });
                }
                Err(err) if err.kind() == ErrorKind::UnknownArgument => {
                    let name = context_str(&err, ContextKind::InvalidArg).unwrap_or_default();
                    let at = work
                        .iter()
                        .rposition(|(_, t)| *t == name || t.starts_with(&format!("{name}=")));
                    match at {
                        Some(i) => unknown.push(work.remove(i)),
                        None => return Err(self.clap_exit(&err, argv)),
                    }
                }
                Err(err) => return Err(self.clap_exit(&err, argv)),
            }
        }
    }

    /// argparse's "ambiguous option": a `--prefix` matching several long
    /// options and none exactly. clap would call it unknown.
    fn check_ambiguous(&self, argv: &[String]) -> Result<(), ParseExit> {
        let longs: Vec<&str> = self
            .cmd
            .get_arguments()
            .filter_map(|a| a.get_long())
            .collect();
        for token in argv {
            if token == "--" {
                break;
            }
            let Some(body) = token.strip_prefix("--") else {
                continue;
            };
            let name = body.split('=').next().unwrap_or(body);
            if name.is_empty() || longs.contains(&name) {
                continue;
            }
            let hits: Vec<String> = longs
                .iter()
                .filter(|l| l.starts_with(name))
                .map(|l| format!("--{l}"))
                .collect();
            if hits.len() > 1 {
                return Err(self.error(&format!(
                    "ambiguous option: --{name} could match {}",
                    hits.join(", ")
                )));
            }
        }
        Ok(())
    }

    /// A clap error in argparse's words.
    fn clap_exit(&self, err: &clap::Error, argv: &[String]) -> ParseExit {
        let arg = || {
            context_str(err, ContextKind::InvalidArg)
                .map(|s| arg_display(&s))
                .unwrap_or_default()
        };
        let message = match err.kind() {
            ErrorKind::DisplayHelp => return self.help_exit(),
            ErrorKind::DisplayVersion => {
                return ParseExit {
                    code: 0,
                    stdout: format!("{} {}\n", self.prog, env!("CARGO_PKG_VERSION")),
                    stderr: String::new(),
                };
            }
            ErrorKind::ArgumentConflict => {
                let mut names = vec![arg()];
                match err.get(ContextKind::PriorArg) {
                    Some(ContextValue::String(s)) => names.push(arg_display(s)),
                    Some(ContextValue::Strings(v)) => {
                        names.extend(v.iter().map(|s| arg_display(s)))
                    }
                    _ => {}
                }
                names.sort_by_key(|n| first_position(argv, n));
                match names.as_slice() {
                    [earlier, later, ..] => {
                        format!("argument {later}: not allowed with argument {earlier}")
                    }
                    _ => clap_message(err),
                }
            }
            ErrorKind::InvalidValue => {
                let value = context_str(err, ContextKind::InvalidValue).unwrap_or_default();
                match err.get(ContextKind::ValidValue) {
                    Some(ContextValue::Strings(valid)) if !valid.is_empty() => {
                        let choices: Vec<String> = valid.iter().map(|v| py_str_repr(v)).collect();
                        format!(
                            "argument {}: invalid choice: {} (choose from {})",
                            arg(),
                            py_str_repr(&value),
                            choices.join(", ")
                        )
                    }
                    _ => format!("argument {}: expected one argument", arg()),
                }
            }
            ErrorKind::ValueValidation => {
                let value = context_str(err, ContextKind::InvalidValue).unwrap_or_default();
                let type_name = std::error::Error::source(err)
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "value".to_string());
                format!(
                    "argument {}: invalid {type_name} value: {}",
                    arg(),
                    py_str_repr(&value)
                )
            }
            ErrorKind::TooManyValues => {
                let value = context_str(err, ContextKind::InvalidValue).unwrap_or_default();
                format!(
                    "argument {}: ignored explicit argument {}",
                    arg(),
                    py_str_repr(&value)
                )
            }
            ErrorKind::MissingRequiredArgument => {
                let missing: Vec<String> = match err.get(ContextKind::InvalidArg) {
                    Some(ContextValue::Strings(v)) => v.iter().map(|s| arg_display(s)).collect(),
                    Some(ContextValue::String(s)) => vec![arg_display(s)],
                    _ => Vec::new(),
                };
                format!(
                    "the following arguments are required: {}",
                    missing.join(", ")
                )
            }
            _ => clap_message(err),
        };
        self.error(&message)
    }
}

fn context_str(err: &clap::Error, kind: ContextKind) -> Option<String> {
    match err.get(kind) {
        Some(ContextValue::String(s)) => Some(s.clone()),
        Some(ContextValue::Strings(v)) => v.first().cloned(),
        _ => None,
    }
}

/// An argument as argparse names it: `--slot` for an option, the metavar for
/// a positional. clap renders them as `--slot <NUM>` and `<NUM|EMAIL>`.
fn arg_display(rendered: &str) -> String {
    let first = rendered.split_whitespace().next().unwrap_or(rendered);
    first
        .trim_end_matches("...")
        .trim_start_matches(['<', '['])
        .trim_end_matches(['>', ']'])
        .to_string()
}

/// Where `--name` (or an abbreviation of it) first appears in argv.
fn first_position(argv: &[String], name: &str) -> usize {
    argv.iter()
        .position(|t| {
            let flag = t.split('=').next().unwrap_or(t);
            flag == name || (flag.len() > 2 && flag.starts_with("--") && name.starts_with(flag))
        })
        .unwrap_or(usize::MAX)
}

/// clap's own first line, for the rare errors argparse words differently.
fn clap_message(err: &clap::Error) -> String {
    let rendered = err.render().to_string();
    let line = rendered.lines().next().unwrap_or("");
    line.strip_prefix("error: ").unwrap_or(line).to_string()
}

/// Python's `repr()` of a string, as argparse quotes a bad value.
fn py_str_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (0x7f..0xa0).contains(&(c as u32)) => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python's `int(str)`: surrounding whitespace and `_` between digits allowed.
fn py_int(raw: &str) -> Result<i64, String> {
    let s = raw.trim();
    strip_digit_underscores(s)
        .and_then(|s| s.parse::<i64>().ok())
        .ok_or_else(|| "int".to_string())
}

/// Python's `float(str)`: also `inf`, `infinity` and `nan`, any case.
fn py_float(raw: &str) -> Result<f64, String> {
    let s = raw.trim();
    strip_digit_underscores(s)
        .and_then(|s| s.parse::<f64>().ok())
        .ok_or_else(|| "float".to_string())
}

/// Remove `_` that sits between two digits; `None` for any other `_`.
fn strip_digit_underscores(s: &str) -> Option<String> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    for (i, &c) in chars.iter().enumerate() {
        if c == '_' {
            let between = i > 0
                && i + 1 < chars.len()
                && chars[i - 1].is_ascii_digit()
                && chars[i + 1].is_ascii_digit();
            if !between {
                return None;
            }
        } else {
            out.push(c);
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Command builders

fn base(name: &'static str) -> Clap {
    Clap::new(name)
        .no_binary_name(true)
        .disable_help_flag(true)
        .disable_version_flag(true)
        .disable_help_subcommand(true)
        .args_override_self(true)
        .infer_long_args(true)
        .arg(
            Arg::new("help")
                .short('h')
                .long("help")
                .action(ArgAction::Help),
        )
}

fn flag(id: &'static str) -> Arg {
    Arg::new(id).long(id).action(ArgAction::SetTrue)
}

fn opt(id: &'static str, value_name: &'static str) -> Arg {
    Arg::new(id)
        .long(id)
        .value_name(value_name)
        .action(ArgAction::Set)
}

fn positional(id: &'static str, value_name: &'static str) -> Arg {
    Arg::new(id)
        .value_name(value_name)
        .action(ArgAction::Set)
        .allow_negative_numbers(true)
}

/// A `--name` / `--no-name` pair (argparse's `BooleanOptionalAction`, or two
/// `store_const` flags sharing a dest): the last one given wins.
fn bool_pair(cmd: Clap, yes: &'static str, no: &'static str) -> Clap {
    cmd.arg(flag(yes).overrides_with(no))
        .arg(flag(no).overrides_with(yes))
}

fn bool_pair_value(m: &ArgMatches, yes: &str, no: &str) -> Option<bool> {
    if m.get_flag(yes) {
        Some(true)
    } else if m.get_flag(no) {
        Some(false)
    } else {
        None
    }
}

fn string(m: &ArgMatches, id: &str) -> Option<String> {
    m.get_one::<String>(id).cloned()
}

// ---------------------------------------------------------------------------
// The main parser

const LEGACY_COMMANDS: &[&str] = &[
    "add-account",
    "remove-account",
    "disable-account",
    "enable-account",
    "list",
    "switch",
    "switch-to",
    "status",
    "purge",
    "export",
    "import",
    "import-usage",
    "tui",
    "watch",
    "menubar",
    "upgrade",
    "add-token",
    "login",
];

const SERVICE_FLAGS: &[&str] = &[
    "install-service",
    "uninstall-service",
    "service-status",
    "foreground",
];

fn main_parser(prog: &str) -> Parser {
    let mut cmd = base("main")
        .version(env!("CARGO_PKG_VERSION"))
        .arg(
            Arg::new("version")
                .long("version")
                .action(ArgAction::Version),
        )
        .arg(flag("debug"))
        .arg(flag("token-status"))
        .arg(flag("json"))
        .arg(opt("strategy", "{best,next-available}").value_parser(["best", "next-available"]))
        .arg(opt("model", "NAMES"))
        .arg(
            opt("slot", "NUM")
                .value_parser(py_int)
                .allow_negative_numbers(true),
        )
        .arg(opt("email", "EMAIL"))
        .arg(flag("sso"))
        .arg(flag("browser"))
        .arg(opt("account", "NUM|EMAIL"))
        .arg(opt("alias", "NAME"))
        .arg(flag("force"))
        .arg(flag("full"))
        .arg(
            opt("hold", "SECONDS")
                .value_parser(py_float)
                .allow_negative_numbers(true),
        );
    for id in SERVICE_FLAGS {
        cmd = cmd.arg(flag(id));
    }
    cmd = cmd.group(ArgGroup::new("service").args(SERVICE_FLAGS).multiple(false));
    cmd = bool_pair(cmd, "auto-switch", "no-auto-switch");

    // The legacy `--flag` interface: hidden, at most one. Declared in the
    // Python's order, which is the order an "ambiguous option" lists them in.
    for id in LEGACY_COMMANDS {
        let arg = match *id {
            "remove-account" | "disable-account" | "enable-account" | "switch-to" => {
                opt(id, "NUM|EMAIL")
            }
            "export" | "import" | "import-usage" => opt(id, "PATH"),
            // nargs="?" with const="": bare means "prompt" / "another account".
            "add-token" | "login" => opt(
                id,
                if *id == "login" {
                    "NUM|EMAIL"
                } else {
                    "TOKEN|-"
                },
            )
            .num_args(0..=1)
            .default_missing_value(""),
            _ => flag(id),
        };
        cmd = cmd.arg(arg.hide(true));
    }
    cmd = cmd.group(
        ArgGroup::new("legacy")
            .args(LEGACY_COMMANDS)
            .multiple(false),
    );

    Parser::new(prog, prog_help(MAIN_TEMPLATE, MAIN_CLAUDE_SWAP, prog), cmd)
}

fn parse_main(argv: &[String], prog: &str) -> Result<Invocation, ParseExit> {
    let parser = main_parser(prog);
    let m = parser.parse(argv)?;
    let flag = |id: &str| m.get_flag(id);
    let value = |id: &str| string(&m, id);

    if !LEGACY_COMMANDS.iter().any(|id| is_given(&m, id)) {
        return Err(parser.error(&format!("no command given — try '{prog} help'")));
    }

    // An empty value is set but would match no command; `--add-token` is
    // exempt, its empty value means "prompt me".
    for (verb, id, metavar) in [
        ("remove", "remove-account", "NUM|EMAIL"),
        ("disable", "disable-account", "NUM|EMAIL"),
        ("enable", "enable-account", "NUM|EMAIL"),
        ("switch", "switch-to", "NUM|EMAIL"),
        ("export", "export", "PATH"),
        ("import", "import", "PATH"),
        ("import-usage", "import-usage", "PATH"),
    ] {
        if value(id).is_some_and(|v| v.is_empty()) {
            return Err(parser.error(&format!("'{verb}' requires a non-empty {metavar}")));
        }
    }

    let list = flag("list");
    let switch = flag("switch");
    let switch_to = value("switch-to");
    let add_account = flag("add-account");
    let add_token = value("add-token");
    let login = value("login");
    let export = value("export");
    let import = value("import");
    let import_usage = value("import-usage");
    let menubar = flag("menubar");
    let json = flag("json");
    let token_status = flag("token-status");
    let strategy = value("strategy");
    let model = value("model");
    let slot = m.get_one::<i64>("slot").copied();
    let email = value("email");
    let account = value("account");
    let alias = value("alias");
    let hold = m.get_one::<f64>("hold").copied();
    let service = SERVICE_FLAGS.iter().find(|id| flag(id)).copied();
    let auto_switch = bool_pair_value(&m, "auto-switch", "no-auto-switch");

    let checks: [(bool, &str); 17] = [
        (
            token_status && !list,
            "--token-status can only be used with 'list'",
        ),
        (
            json && !(list || flag("status") || switch || switch_to.is_some()),
            "--json can only be used with 'list', 'status', or 'switch'",
        ),
        (
            json && token_status,
            "--token-status cannot be combined with --json",
        ),
        (
            strategy.is_some() && !switch,
            "--strategy can only be used with bare 'switch'",
        ),
        (
            model.is_some() && strategy.is_none(),
            "--model can only be used with 'switch --strategy best' or \
             'switch --strategy next-available'",
        ),
        (
            slot.is_some() && !(add_account || add_token.is_some()),
            "--slot can only be used with 'add' or 'add-token'",
        ),
        (
            email.is_some() && add_token.is_none() && login.is_none(),
            "--email can only be used with 'add-token' or 'login'",
        ),
        (
            flag("sso") && login.is_none(),
            "--sso can only be used with 'login'",
        ),
        (
            flag("browser") && login.is_none(),
            "--browser can only be used with 'login'",
        ),
        (
            account.is_some() && export.is_none(),
            "--account can only be used with 'export'",
        ),
        (
            alias.is_some() && !(add_account || login.is_some()),
            "--alias can only be used with 'add' or 'login'",
        ),
        (
            flag("force") && import.is_none() && switch_to.is_none(),
            "--force can only be used with 'import' or 'switch <num|email>'",
        ),
        (
            flag("full") && export.is_none(),
            "--full can only be used with 'export'",
        ),
        (
            hold.is_some() && import_usage.is_none(),
            "--hold can only be used with 'import-usage'",
        ),
        (
            hold.is_some_and(|h| !(h.is_finite() && h >= 0.0)),
            "--hold must be a non-negative number of seconds",
        ),
        (
            service.is_some() && !menubar,
            "--install-service, --uninstall-service, --service-status and \
             --foreground can only be used with 'menubar'",
        ),
        (
            auto_switch.is_some() && (!menubar || service.is_some_and(|s| s != "install-service")),
            "--auto-switch/--no-auto-switch can only be used with \
             'menubar' or 'menubar --install-service'",
        ),
    ];
    if let Some((_, message)) = checks.iter().find(|(failed, _)| *failed) {
        return Err(parser.error(message));
    }

    let command = if add_account {
        Command::Add { slot, alias }
    } else if let Some(token) = add_token {
        Command::AddToken {
            token: Some(token).filter(|t| !t.is_empty()),
            email,
            slot,
        }
    } else if let Some(target) = login {
        Command::Login {
            account: Some(target).filter(|t| !t.is_empty()),
            email,
            sso: flag("sso"),
            browser: flag("browser"),
            alias,
        }
    } else if let Some(account) = value("remove-account") {
        Command::Remove { account }
    } else if let Some(account) = value("disable-account") {
        Command::Disable { account }
    } else if let Some(account) = value("enable-account") {
        Command::Enable { account }
    } else if list {
        Command::List { json, token_status }
    } else if switch {
        Command::Switch {
            strategy: strategy.map(|s| match s.as_str() {
                "best" => SwitchStrategy::Best,
                _ => SwitchStrategy::NextAvailable,
            }),
            model,
            json,
        }
    } else if let Some(target) = switch_to {
        Command::SwitchTo {
            target,
            force: flag("force"),
            json,
        }
    } else if flag("status") {
        Command::Status { json }
    } else if flag("purge") {
        Command::Purge
    } else if let Some(path) = export {
        Command::Export {
            path,
            account,
            full: flag("full"),
        }
    } else if let Some(path) = import {
        Command::Import {
            path,
            force: flag("force"),
        }
    } else if let Some(path) = import_usage {
        Command::ImportUsage { path, hold }
    } else if flag("tui") {
        Command::Tui
    } else if flag("watch") {
        Command::Watch
    } else if menubar {
        let action = match service {
            Some("install-service") => MenubarAction::InstallService,
            Some("uninstall-service") => MenubarAction::UninstallService,
            Some("service-status") => MenubarAction::ServiceStatus,
            Some(_) => MenubarAction::Foreground,
            None => MenubarAction::Start,
        };
        Command::Menubar {
            action,
            auto_switch,
        }
    } else {
        Command::Upgrade
    };
    Ok(Invocation {
        debug: flag("debug"),
        command,
    })
}

/// Whether a legacy command was given: a set flag, or a present value.
fn is_given(m: &ArgMatches, id: &str) -> bool {
    match m.try_get_one::<bool>(id) {
        Ok(Some(set)) => *set,
        _ => m.get_one::<String>(id).is_some(),
    }
}

// ---------------------------------------------------------------------------
// Pre-dispatched parsers

fn with_debug(cmd: Clap) -> Clap {
    cmd.arg(flag("debug"))
}

fn parse_run(argv: &[String], prog: &str) -> Result<Invocation, ParseExit> {
    // Everything after the first `--` belongs to claude, unparsed.
    let (head, tail) = match argv.iter().position(|a| a == "--") {
        Some(i) => (&argv[..i], argv[i + 1..].to_vec()),
        None => (argv, Vec::new()),
    };
    let mut cmd = base("run")
        .arg(positional("account", "NUM|EMAIL"))
        .arg(flag("no-share"));
    cmd = bool_pair(cmd, "share-history", "no-share-history");
    cmd = with_debug(cmd.arg(flag("require-session")));
    let parser = Parser::new(
        format!("{prog} run"),
        prog_help(RUN_TEMPLATE, RUN_CLAUDE_SWAP, prog),
        cmd,
    );
    let m = parser.parse(head)?;
    Ok(Invocation {
        debug: m.get_flag("debug"),
        command: Command::Run(RunArgs {
            account: string(&m, "account"),
            no_share: m.get_flag("no-share"),
            share_history: bool_pair_value(&m, "share-history", "no-share-history"),
            require_session: m.get_flag("require-session"),
            claude_args: tail,
        }),
    })
}

fn parse_auto(argv: &[String]) -> Result<Invocation, ParseExit> {
    let number = |id: &'static str, value_name: &'static str| {
        opt(id, value_name)
            .value_parser(py_float)
            .allow_negative_numbers(true)
    };
    let mut cmd = base("auto")
        .arg(flag("once"))
        .arg(flag("json"))
        .arg(number("interval", "SECONDS"))
        .arg(number("threshold", "PCT"))
        .arg(number("weekly-threshold", "PCT"))
        .arg(number("cooldown", "SECONDS"))
        .arg(opt("model", "NAMES"));
    cmd = bool_pair(
        cmd,
        "include-api-key-accounts",
        "no-include-api-key-accounts",
    );
    cmd = with_debug(
        cmd.arg(opt("strategy", "STRATEGY").value_parser(AUTOSWITCH_STRATEGIES.to_vec()))
            .arg(flag("dry-run")),
    );
    let parser = Parser::new("cswap auto", AUTO_HELP, cmd);
    let m = parser.parse(argv)?;
    let number = |id: &str| m.get_one::<f64>(id).copied();
    Ok(Invocation {
        debug: m.get_flag("debug"),
        command: Command::Auto(AutoArgs {
            once: m.get_flag("once"),
            json: m.get_flag("json"),
            dry_run: m.get_flag("dry-run"),
            interval: number("interval"),
            threshold: number("threshold"),
            weekly_threshold: number("weekly-threshold"),
            cooldown: number("cooldown"),
            model: string(&m, "model"),
            include_api_key_accounts: bool_pair_value(
                &m,
                "include-api-key-accounts",
                "no-include-api-key-accounts",
            ),
            strategy: string(&m, "strategy"),
        }),
    })
}

const CONFIG_ACTIONS: &[&str] = &["list", "get", "set", "unset", "path"];

/// `config` takes an action subparser. argparse hands the subparser everything
/// after the action and reports what neither parser knew from the top-level
/// parser, so the two stages are run here the same way: the top level sees the
/// options before the action (it has no option that takes a value, so the first
/// other token is the action).
fn parse_config(argv: &[String]) -> Result<Invocation, ParseExit> {
    let root = Parser::new(
        "cswap config",
        CONFIG_HELP,
        with_debug(base("config").arg(flag("json"))),
    );
    let split = argv
        .iter()
        .position(|a| a == "-" || !a.starts_with('-'))
        .unwrap_or(argv.len());
    let top = root.parse_known(&argv[..split])?;
    let mut unknown = top.unknown;

    let mut sub_json = false;
    let action = match argv.get(split) {
        None => ConfigAction::List,
        Some(name) => {
            if !CONFIG_ACTIONS.contains(&name.as_str()) {
                let choices: Vec<String> = CONFIG_ACTIONS.iter().map(|c| py_str_repr(c)).collect();
                return Err(root.error(&format!(
                    "argument {{{}}}: invalid choice: {} (choose from {})",
                    CONFIG_ACTIONS.join(","),
                    py_str_repr(name),
                    choices.join(", ")
                )));
            }
            let key = || positional("key", "KEY").required(true);
            let (help, cmd) = match name.as_str() {
                "list" => (CONFIG_LIST_HELP, base("list").arg(flag("json"))),
                "get" => (CONFIG_GET_HELP, base("get").arg(key()).arg(flag("json"))),
                "set" => (
                    CONFIG_SET_HELP,
                    base("set")
                        .arg(key())
                        .arg(positional("value", "VALUE").required(true)),
                ),
                "unset" => (CONFIG_UNSET_HELP, base("unset").arg(key())),
                _ => (CONFIG_PATH_HELP, base("path")),
            };
            let sub = Parser::new(format!("cswap config {name}"), help, cmd);
            let matched = sub.parse_known(&argv[split + 1..])?;
            unknown.extend(matched.unknown);
            let m = matched.matches;
            sub_json = m.try_get_one::<bool>("json").ok().flatten() == Some(&true);
            let key = || string(&m, "key").unwrap_or_default();
            match name.as_str() {
                "list" => ConfigAction::List,
                "get" => ConfigAction::Get { key: key() },
                "set" => ConfigAction::Set {
                    key: key(),
                    value: string(&m, "value").unwrap_or_default(),
                },
                "unset" => ConfigAction::Unset { key: key() },
                _ => ConfigAction::Path,
            }
        }
    };
    root.reject_unknown(&unknown)?;

    let json = top.matches.get_flag("json") || sub_json;
    if json && !matches!(action, ConfigAction::List | ConfigAction::Get { .. }) {
        return Err(root.error("--json can only be used with list or get"));
    }
    Ok(Invocation {
        debug: top.matches.get_flag("debug"),
        command: Command::Config { json, action },
    })
}

fn parse_map(argv: &[String]) -> Result<Invocation, ParseExit> {
    let cmd = with_debug(
        base("map")
            .arg(positional("account", "NUM|EMAIL"))
            .arg(positional("path", "PATH")),
    );
    let m = Parser::new("cswap map", MAP_HELP, cmd).parse(argv)?;
    Ok(Invocation {
        debug: m.get_flag("debug"),
        command: Command::Map {
            account: string(&m, "account"),
            path: string(&m, "path"),
        },
    })
}

fn parse_unmap(argv: &[String]) -> Result<Invocation, ParseExit> {
    let cmd = with_debug(base("unmap").arg(positional("path", "PATH")));
    let m = Parser::new("cswap unmap", UNMAP_HELP, cmd).parse(argv)?;
    Ok(Invocation {
        debug: m.get_flag("debug"),
        command: Command::Unmap {
            path: string(&m, "path"),
        },
    })
}

fn parse_unclaimed(argv: &[String], prog: &str) -> Result<Invocation, ParseExit> {
    let cmd = with_debug(base("unclaimed").arg(opt("purge", "ID")));
    let help = prog_help(UNCLAIMED_TEMPLATE, UNCLAIMED_CLAUDE_SWAP, prog);
    let m = Parser::new(format!("{prog} unclaimed"), help, cmd).parse(argv)?;
    Ok(Invocation {
        debug: m.get_flag("debug"),
        command: Command::Unclaimed {
            // An empty id lists, as the Python's truthiness test does.
            purge: string(&m, "purge").filter(|id| !id.is_empty()),
        },
    })
}

fn parse_swap(argv: &[String], prog: &str) -> Result<Invocation, ParseExit> {
    let cmd = with_debug(
        base("swap")
            .arg(positional("first", "NUM|EMAIL|ALIAS").required(true))
            .arg(positional("second", "NUM|EMAIL|ALIAS").required(true)),
    );
    let help = prog_help(SWAP_TEMPLATE, SWAP_CLAUDE_SWAP, prog);
    let m = Parser::new(format!("{prog} swap"), help, cmd).parse(argv)?;
    Ok(Invocation {
        debug: m.get_flag("debug"),
        command: Command::Swap {
            first: string(&m, "first").unwrap_or_default(),
            second: string(&m, "second").unwrap_or_default(),
        },
    })
}

fn parse_move(argv: &[String], prog: &str) -> Result<Invocation, ParseExit> {
    let cmd = with_debug(
        base("move")
            .arg(positional("account", "NUM|EMAIL|ALIAS").required(true))
            .arg(positional("slot", "SLOT").required(true)),
    );
    let help = prog_help(MOVE_TEMPLATE, MOVE_CLAUDE_SWAP, prog);
    let m = Parser::new(format!("{prog} move"), help, cmd).parse(argv)?;
    Ok(Invocation {
        debug: m.get_flag("debug"),
        command: Command::Move {
            account: string(&m, "account").unwrap_or_default(),
            slot: string(&m, "slot").unwrap_or_default(),
        },
    })
}

/// The shared shape of `alias`, `threshold` and `priority`: an optional
/// account, an optional value, and `--unset`.
struct SettingParse {
    debug: bool,
    unset: bool,
    account: Option<String>,
    value: Option<String>,
}

fn parse_setting(parser: &Parser, argv: &[String]) -> Result<SettingParse, ParseExit> {
    let m = parser.parse(argv)?;
    Ok(SettingParse {
        debug: m.get_flag("debug"),
        unset: m.get_flag("unset"),
        account: string(&m, "account"),
        value: string(&m, "value"),
    })
}

fn setting_parser(
    name: &'static str,
    help: &'static str,
    account_metavar: &'static str,
    value_metavar: &'static str,
) -> Parser {
    let cmd = with_debug(
        base(name)
            .arg(positional("account", account_metavar))
            .arg(positional("value", value_metavar))
            .arg(flag("unset")),
    );
    Parser::new(format!("cswap {name}"), help, cmd)
}

fn setting_command(p: SettingParse) -> AccountSetting {
    match (p.account, p.unset) {
        (None, _) => AccountSetting::List,
        (Some(account), true) => AccountSetting::Unset { account },
        (Some(account), false) => AccountSetting::Set {
            account,
            value: p.value.unwrap_or_default(),
        },
    }
}

fn parse_alias(argv: &[String]) -> Result<Invocation, ParseExit> {
    let parser = setting_parser("alias", ALIAS_HELP, "NUM|EMAIL", "NAME");
    let p = parse_setting(&parser, argv)?;
    // Truthiness, as the Python tests it: an empty NAME counts as none.
    let named = p.value.as_deref().is_some_and(|v| !v.is_empty());
    if p.unset && named {
        return Err(parser.error("--unset does not take a NAME argument"));
    }
    if p.unset && p.account.is_none() {
        return Err(parser.error("NUM|EMAIL is required with --unset"));
    }
    if p.account.is_some() && !p.unset && !named {
        return Err(parser.error("NAME is required (or pass --unset to remove the alias)"));
    }
    Ok(Invocation {
        debug: p.debug,
        command: Command::Alias(setting_command(p)),
    })
}

fn parse_threshold(argv: &[String]) -> Result<Invocation, ParseExit> {
    let parser = setting_parser("threshold", THRESHOLD_HELP, "NUM|EMAIL", "PCT");
    let p = parse_setting(&parser, argv)?;
    // An empty PCT passes the parser (the setter rejects it) but is not
    // "a PCT argument" next to --unset: the Python's truthiness.
    if p.unset && p.value.as_deref().is_some_and(|v| !v.is_empty()) {
        return Err(parser.error("--unset does not take a PCT argument"));
    }
    if p.unset && p.account.is_none() {
        return Err(parser.error("NUM|EMAIL is required with --unset"));
    }
    if p.account.is_some() && !p.unset && p.value.is_none() {
        return Err(parser.error("PCT is required (or pass --unset to remove the override)"));
    }
    Ok(Invocation {
        debug: p.debug,
        command: Command::Threshold(setting_command(p)),
    })
}

fn parse_priority(argv: &[String]) -> Result<Invocation, ParseExit> {
    let parser = setting_parser("priority", PRIORITY_HELP, "NUM|EMAIL|ALIAS", "TIER");
    let p = parse_setting(&parser, argv)?;
    if p.unset && p.value.is_some() {
        return Err(parser.error("--unset does not take a TIER argument"));
    }
    if p.unset && p.account.is_none() {
        return Err(parser.error("NUM|EMAIL|ALIAS is required with --unset"));
    }
    if p.account.is_some() && p.value.is_none() && !p.unset {
        return Err(parser.error("TIER is required (or pass --unset)"));
    }
    Ok(Invocation {
        debug: p.debug,
        command: Command::Priority(setting_command(p)),
    })
}

/// `cswap fallback [NUM|EMAIL|ALIAS] [--unset]`, shaped like `priority`
/// without the value: an account marks it, `--unset` clears the mark, and no
/// account lists. `--report` (with `--reset` and `--json`) reports the time
/// spent on fallback accounts instead.
fn parse_fallback(argv: &[String]) -> Result<Invocation, ParseExit> {
    let cmd = with_debug(
        base("fallback")
            .arg(positional("account", "NUM|EMAIL|ALIAS"))
            .arg(flag("unset"))
            .arg(flag("report"))
            .arg(flag("reset"))
            .arg(flag("json")),
    );
    let parser = Parser::new("cswap fallback", FALLBACK_HELP, cmd);
    let m = parser.parse(argv)?;
    let unset = m.get_flag("unset");
    let (report, reset, json) = (
        m.get_flag("report"),
        m.get_flag("reset"),
        m.get_flag("json"),
    );
    let account = string(&m, "account");
    let action = if report {
        if account.is_some() || unset {
            return Err(parser.error("--report takes no NUM|EMAIL|ALIAS and no --unset"));
        }
        FallbackAction::Report { json, reset }
    } else if reset || json {
        return Err(parser.error("--reset and --json go with --report"));
    } else {
        match (account, unset) {
            (None, true) => return Err(parser.error("NUM|EMAIL|ALIAS is required with --unset")),
            (None, false) => FallbackAction::List,
            (Some(account), true) => FallbackAction::Unset { account },
            (Some(account), false) => FallbackAction::Set { account },
        }
    };
    Ok(Invocation {
        debug: m.get_flag("debug"),
        command: Command::Fallback(action),
    })
}

/// `cswap current [--json] [--field FIELD]`.
fn parse_current(argv: &[String]) -> Result<Invocation, ParseExit> {
    let cmd = with_debug(base("current").arg(flag("json")).arg(opt("field", "FIELD")));
    let parser = Parser::new("cswap current", CURRENT_HELP, cmd);
    let m = parser.parse(argv)?;
    let field = match string(&m, "field").as_deref() {
        None => None,
        Some("number") => Some(CurrentField::Number),
        Some("email") => Some(CurrentField::Email),
        Some("alias") => Some(CurrentField::Alias),
        Some("org") => Some(CurrentField::Org),
        Some("org-uuid") => Some(CurrentField::OrgUuid),
        Some(other) => {
            let choices: Vec<String> = CURRENT_FIELDS.iter().map(|c| py_str_repr(c)).collect();
            return Err(parser.error(&format!(
                "argument --field: invalid choice: {} (choose from {})",
                py_str_repr(other),
                choices.join(", ")
            )));
        }
    };
    let json = m.get_flag("json");
    if json && field.is_some() {
        return Err(parser.error("argument --field: not allowed with argument --json"));
    }
    Ok(Invocation {
        debug: m.get_flag("debug"),
        command: Command::Current { json, field },
    })
}

fn parse_service(argv: &[String]) -> Result<Invocation, ParseExit> {
    let cmd = with_debug(
        base("service")
            .arg(positional("action", "ACTION"))
            .arg(flag("json")),
    );
    let parser = Parser::new("cswap service", SERVICE_HELP, cmd);
    let m = parser.parse(argv)?;
    let action = match string(&m, "action").as_deref() {
        None => ServiceAction::Status,
        Some("install") => ServiceAction::Install,
        Some("uninstall") => ServiceAction::Uninstall,
        Some("start") => ServiceAction::Start,
        Some("stop") => ServiceAction::Stop,
        Some("restart") => ServiceAction::Restart,
        Some("status") => ServiceAction::Status,
        Some(other) => {
            let choices: Vec<String> = SERVICE_ACTIONS.iter().map(|c| py_str_repr(c)).collect();
            return Err(parser.error(&format!(
                "argument ACTION: invalid choice: {} (choose from {})",
                py_str_repr(other),
                choices.join(", ")
            )));
        }
    };
    Ok(Invocation {
        debug: m.get_flag("debug"),
        command: Command::Service {
            action,
            json: m.get_flag("json"),
        },
    })
}
