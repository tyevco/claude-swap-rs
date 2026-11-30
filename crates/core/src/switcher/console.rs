//! Where the switcher's human output goes.
//!
//! Python prints straight to `sys.stdout`/`sys.stderr` through `print()` and
//! `printer.warning()`. Here the destination and the styling are a value the
//! caller hands the switcher: the CLI passes the real streams, tests a buffer
//! they read back (pytest's `capsys`).

use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};

use crate::printer::Printer;

type Sink = Arc<Mutex<dyn Write + Send>>;

/// A writer shared with a test, which reads what was written.
#[derive(Debug, Clone, Default)]
pub struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    /// Everything written so far, then clear it (`capsys.readouterr()`).
    pub fn take(&self) -> String {
        let mut buf = self.0.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&std::mem::take(&mut *buf)).into_owned()
    }
}

impl Write for Captured {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Where answers to a prompt come from.
#[derive(Clone)]
enum Input {
    /// The process's stdin (and its terminal, for a secret).
    Stdio,
    /// Lines a test queued; empty reads as end of input.
    Scripted(Arc<Mutex<VecDeque<String>>>),
}

/// A test's handle on a captured console's input: lines pushed here are what
/// the next prompts read.
#[derive(Debug, Clone, Default)]
pub struct ScriptedInput(Arc<Mutex<VecDeque<String>>>);

impl ScriptedInput {
    /// Queue one line (without its newline).
    pub fn push(&self, line: &str) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(line.to_owned());
    }
}

/// Stdout and stderr, and the [`Printer`] that styles what goes to them.
#[derive(Clone)]
pub struct Console {
    pub printer: Printer,
    out: Sink,
    err: Sink,
    input: Input,
    scripted: ScriptedInput,
}

impl std::fmt::Debug for Console {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Console")
            .field("printer", &self.printer)
            .finish_non_exhaustive()
    }
}

impl Console {
    /// The process's own stdout and stderr.
    pub fn stdio(printer: Printer) -> Self {
        Console {
            printer,
            out: Arc::new(Mutex::new(std::io::stdout())),
            err: Arc::new(Mutex::new(std::io::stderr())),
            input: Input::Stdio,
            scripted: ScriptedInput::default(),
        }
    }

    /// This console with its stdout pointed at its stderr. `cswap run` hands
    /// stdout to claude, whose caller may read it as data, so every notice on
    /// the way to the launch goes to stderr.
    pub fn stdout_to_stderr(&self) -> Self {
        Console {
            printer: self.printer,
            out: self.err.clone(),
            err: self.err.clone(),
            input: self.input.clone(),
            scripted: self.scripted.clone(),
        }
    }

    /// Output into buffers: `(console, stdout, stderr)`.
    ///
    /// Prompts read the lines queued on [`Console::scripted_input`]; with none
    /// queued they read end of input.
    pub fn captured(printer: Printer) -> (Self, Captured, Captured) {
        let out = Captured::default();
        let err = Captured::default();
        let scripted = ScriptedInput::default();
        let console = Console {
            printer,
            out: Arc::new(Mutex::new(out.clone())),
            err: Arc::new(Mutex::new(err.clone())),
            input: Input::Scripted(scripted.0.clone()),
            scripted,
        };
        (console, out, err)
    }

    /// The queue a captured console's prompts read from.
    pub fn scripted_input(&self) -> ScriptedInput {
        self.scripted.clone()
    }

    fn write_line(sink: &Sink, line: &str) {
        let mut w = sink.lock().unwrap_or_else(|e| e.into_inner());
        let _ = writeln!(w, "{line}");
        let _ = w.flush();
    }

    /// `print(line)`.
    pub fn line(&self, line: &str) {
        Self::write_line(&self.out, line);
    }

    /// `print(line, file=sys.stderr)`.
    pub fn err_line(&self, line: &str) {
        Self::write_line(&self.err, line);
    }

    /// One line of input without its line ending; `None` at end of input
    /// (Python's `EOFError`) or on a read error.
    fn next_line(&self) -> Option<String> {
        match &self.input {
            Input::Scripted(q) => q.lock().unwrap_or_else(|e| e.into_inner()).pop_front(),
            Input::Stdio => {
                let mut line = String::new();
                match std::io::stdin().lock().read_line(&mut line) {
                    Ok(0) | Err(_) => None,
                    Ok(_) => {
                        let trimmed = line.strip_suffix('\n').unwrap_or(&line);
                        Some(trimmed.strip_suffix('\r').unwrap_or(trimmed).to_owned())
                    }
                }
            }
        }
    }

    /// `input(question)`: `question` on stdout with no newline, then one line
    /// of input. `None` at end of input.
    pub fn prompt(&self, question: &str) -> Option<String> {
        {
            let mut w = self.out.lock().unwrap_or_else(|e| e.into_inner());
            let _ = write!(w, "{question}");
            let _ = w.flush();
        }
        self.next_line()
    }

    /// `sys.stdin.readline()` without its newline; `""` at end of input.
    pub fn read_line(&self) -> String {
        self.next_line().unwrap_or_default()
    }

    /// `getpass.getpass(question)`: the question on stderr and one line read
    /// with terminal echo off (on Unix, through `stty`; elsewhere the line is
    /// read as typed). `""` at end of input.
    pub fn secret(&self, question: &str) -> String {
        {
            let mut w = self.err.lock().unwrap_or_else(|e| e.into_inner());
            let _ = write!(w, "{question}");
            let _ = w.flush();
        }
        let echo_off = matches!(self.input, Input::Stdio) && set_echo(false);
        let line = self.next_line();
        if echo_off {
            set_echo(true);
            self.err_line("");
        }
        line.unwrap_or_default()
    }

    /// `printer.warning(msg)`: a yellow line on stdout.
    pub fn warning(&self, msg: &str) {
        self.line(&self.printer.yellowed(msg));
    }
}

/// Turn the controlling terminal's echo on or off; whether it worked.
#[cfg(unix)]
fn set_echo(on: bool) -> bool {
    std::process::Command::new("stty")
        .arg(if on { "echo" } else { "-echo" })
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(not(unix))]
fn set_echo(_on: bool) -> bool {
    false
}
