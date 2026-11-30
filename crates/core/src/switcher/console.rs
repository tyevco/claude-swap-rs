//! Where the switcher's human output goes.
//!
//! Python prints straight to `sys.stdout`/`sys.stderr` through `print()` and
//! `printer.warning()`. Here the destination and the styling are a value the
//! caller hands the switcher: the CLI passes the real streams, tests a buffer
//! they read back (pytest's `capsys`).

use std::io::Write;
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

/// Stdout and stderr, and the [`Printer`] that styles what goes to them.
#[derive(Clone)]
pub struct Console {
    pub printer: Printer,
    out: Sink,
    err: Sink,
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
        }
    }

    /// Output into buffers: `(console, stdout, stderr)`.
    pub fn captured(printer: Printer) -> (Self, Captured, Captured) {
        let out = Captured::default();
        let err = Captured::default();
        let console = Console {
            printer,
            out: Arc::new(Mutex::new(out.clone())),
            err: Arc::new(Mutex::new(err.clone())),
        };
        (console, out, err)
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

    /// `printer.warning(msg)`: a yellow line on stdout.
    pub fn warning(&self, msg: &str) {
        self.line(&self.printer.yellowed(msg));
    }
}
