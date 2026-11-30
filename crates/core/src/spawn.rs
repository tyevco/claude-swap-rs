//! Run a helper process with a time limit. Ports the part of `spawn.py` cswap
//! needs.
//!
//! `spawn.py` routes macOS helpers through `posix_spawn` so the parent's
//! malloc-stack-logging state is not inherited by a `fork` (which printed
//! "MallocStackLogging: can't turn off malloc stack logging" into the terminal).
//! `std::process::Command` already uses `posix_spawn` where it can, so this
//! module only adds the timeout and stdin handling.

use std::io::{self, Read, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    /// The exit code; `-1` when the process ended by a signal.
    pub fn code(&self) -> i32 {
        self.status.code().unwrap_or(-1)
    }
}

#[derive(Debug)]
pub enum RunError {
    /// The program could not be started.
    Io(io::Error),
    /// It ran past the limit and was killed.
    Timeout(Duration),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Io(e) => write!(f, "{e}"),
            RunError::Timeout(d) => write!(f, "timed out after {}s", d.as_secs_f64()),
        }
    }
}

/// Run `cmd` to completion, feeding it `stdin` and capturing its output. Killed
/// and reported as [`RunError::Timeout`] once `timeout` passes.
pub fn run(cmd: &mut Command, stdin: Option<&[u8]>, timeout: Duration) -> Result<Output, RunError> {
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(RunError::Io)?;
    if let (Some(data), Some(mut pipe)) = (stdin, child.stdin.take()) {
        // Small payloads only (one command line), so a full pipe cannot deadlock.
        let _ = pipe.write_all(data);
    }
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = out_pipe.as_mut() {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = err_pipe.as_mut() {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait().map_err(RunError::Io)? {
            Some(status) => break status,
            None if start.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RunError::Timeout(timeout));
            }
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    };
    Ok(Output {
        status,
        stdout: out_reader.join().unwrap_or_default(),
        stderr: err_reader.join().unwrap_or_default(),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn captures_output_and_feeds_stdin() {
        let out = run(
            Command::new("/bin/sh").args(["-c", "cat; echo err >&2; exit 3"]),
            Some(b"hello"),
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(out.code(), 3);
        assert_eq!(out.stdout, b"hello");
        assert_eq!(out.stderr, b"err\n");
    }

    #[test]
    fn kills_a_process_past_its_limit() {
        let t0 = Instant::now();
        let r = run(
            Command::new("/bin/sh").args(["-c", "sleep 10"]),
            None,
            Duration::from_millis(200),
        );
        assert!(matches!(r, Err(RunError::Timeout(_))));
        assert!(t0.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn a_missing_program_is_an_io_error() {
        let r = run(
            &mut Command::new("/nonexistent/x"),
            None,
            Duration::from_secs(1),
        );
        assert!(matches!(r, Err(RunError::Io(_))));
    }
}
