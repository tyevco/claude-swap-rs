//! `cswap` / `claude-swap`: the command line. Parses input and renders output;
//! account logic lives in `cswap-core`.
//!
//! Ports `cli.py`'s entry point. Parsing is complete ([`parse`]); no command's
//! behaviour is ported yet, so every command ends in a "not ported yet" error,
//! reported the way the Python reports a handled `ClaudeSwitchError`: `Error:
//! <message>` on stderr, or with `--json` a `{"schemaVersion": 1, "error":
//! {...}}` envelope on stdout, exit 1 either way.

pub mod parse;

use std::ffi::OsStr;
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;

use cswap_core::pyjson;
use serde_json::json;

use parse::{Command, Invocation};

/// The `schemaVersion` of `--json` output (`json_output.SCHEMA_VERSION`).
const JSON_SCHEMA_VERSION: i64 = 1;

/// What a run prints and how it exits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub code: u8,
    pub stdout: String,
    pub stderr: String,
}

/// A handled command failure (the Python's `ClaudeSwitchError`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandError {
    /// The `error.type` of the JSON envelope: the Python exception class name.
    pub type_name: &'static str,
    pub message: String,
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

/// Run one command: everything `main()` does, with the output captured.
pub fn execute(argv: &[String], prog: &str, interactive: bool) -> Outcome {
    let invocation = match parse::parse(argv, prog, interactive) {
        Ok(invocation) => invocation,
        Err(exit) => {
            return Outcome {
                code: exit.code,
                stdout: exit.stdout,
                stderr: exit.stderr,
            };
        }
    };
    match dispatch(&invocation, prog) {
        Ok(code) => Outcome {
            code,
            stdout: String::new(),
            stderr: String::new(),
        },
        Err(err) => render_error(&invocation.command, &err),
    }
}

/// Run the command. Nothing is ported yet.
fn dispatch(invocation: &Invocation, prog: &str) -> Result<u8, CommandError> {
    Err(CommandError {
        type_name: "NotPortedError",
        message: format!("'{prog} {}' is not ported yet", invocation.command.verb()),
    })
}

/// A handled error: the JSON envelope on stdout in JSON mode (stdout stays
/// parseable), otherwise `Error: <message>` on stderr; exit 1. `auto --json`
/// writes JSON Lines, so its envelope is compact; the others are indented.
fn render_error(command: &Command, err: &CommandError) -> Outcome {
    if command.json() {
        let envelope = json!({
            "schemaVersion": JSON_SCHEMA_VERSION,
            "error": {"type": err.type_name, "message": err.message},
        });
        let text = if matches!(command, Command::Auto(_)) {
            pyjson::dumps(&envelope)
        } else {
            pyjson::dumps_indent2(&envelope)
        };
        Outcome {
            code: 1,
            stdout: format!("{text}\n"),
            stderr: String::new(),
        }
    } else {
        Outcome {
            code: 1,
            stdout: String::new(),
            stderr: format!("Error: {}\n", err.message),
        }
    }
}

/// Entry point shared by the `cswap` and `claude-swap` binaries.
pub fn run() -> ExitCode {
    let mut args = std::env::args_os();
    let prog = prog_name(args.next().as_deref());
    let argv: Vec<String> = args.map(|a| a.to_string_lossy().into_owned()).collect();
    // Bare `cswap` opens the dashboard only for a person at a terminal.
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let outcome = execute(&argv, &prog, interactive);
    // A closed pipe is not worth a panic; the exit code still reports.
    let _ = std::io::stdout().write_all(outcome.stdout.as_bytes());
    let _ = std::io::stderr().write_all(outcome.stderr.as_bytes());
    ExitCode::from(outcome.code)
}
