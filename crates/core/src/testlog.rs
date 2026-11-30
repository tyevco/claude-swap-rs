//! Log capture for tests: a process-wide logger that keeps each thread's
//! records apart, so tests running in parallel each see only their own lines.
//!
//! Only this crate's records are kept. The HTTP stack (`ureq`, `rustls`) logs
//! exchanges at debug and trace, bytes included; the CLI's logger drops those
//! targets, and tests assert on cswap's own lines.

use std::cell::RefCell;
use std::sync::Once;

#[derive(Debug, Clone)]
pub struct Record {
    pub level: log::Level,
    pub message: String,
}

thread_local! {
    static RECORDS: RefCell<Vec<Record>> = const { RefCell::new(Vec::new()) };
}

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, record: &log::Record) {
        if !record.target().starts_with("cswap_core") {
            return;
        }
        RECORDS.with(|r| {
            r.borrow_mut().push(Record {
                level: record.level(),
                message: record.args().to_string(),
            })
        });
    }
    fn flush(&self) {}
}

/// Start capturing on this thread, dropping anything captured before.
pub fn capture() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = log::set_logger(&Capture);
        log::set_max_level(log::LevelFilter::Trace);
    });
    RECORDS.with(|r| r.borrow_mut().clear());
}

/// Everything this thread logged since [`capture`].
pub fn records() -> Vec<Record> {
    RECORDS.with(|r| r.borrow().clone())
}

/// The messages at `level` exactly.
pub fn at(level: log::Level) -> Vec<String> {
    records()
        .into_iter()
        .filter(|r| r.level == level)
        .map(|r| r.message)
        .collect()
}

/// All captured messages joined by newlines (pytest's `caplog.text`).
pub fn text() -> String {
    records()
        .into_iter()
        .map(|r| r.message)
        .collect::<Vec<_>>()
        .join("\n")
}
