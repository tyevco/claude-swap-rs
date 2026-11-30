//! The log file and `--debug` console output. Ports `logging_config.py`.
//!
//! Records go to `claude-swap.log` in the backup root, rotated at 1 MiB with
//! three old files kept (`claude-swap.log.1` .. `.3`), as Python's
//! `RotatingFileHandler(maxBytes=1 MiB, backupCount=3)` does: before a record
//! is written, the file rolls over if the record would take it to the limit.
//! The level is INFO, or DEBUG with `--debug`, which also echoes every record
//! to stderr as `LEVEL: message`.
//!
//! The directory is not created when the logger is built, only when the first
//! record is written: a no-op run (`cswap status` with no managed accounts)
//! must not lay down the backup root, which would later trip the legacy → XDG
//! migration's collision check if a legacy directory appeared between runs.
//!
//! Only cswap's own records are kept (targets `cswap` and `cswap_core`). The
//! HTTP stack (`ureq`, `rustls`) logs whole exchanges, bytes and headers
//! included, at debug and trace; those would put tokens in the log file.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use cswap_core::Env;

/// The log file's name inside the log directory.
pub const LOG_FILENAME: &str = "claude-swap.log";
/// Size at which the file rolls over.
pub const MAX_BYTES: u64 = 1024 * 1024;
/// Rolled-over files kept.
pub const BACKUP_COUNT: u32 = 3;

/// Whether a record's target is cswap's own (the CLI crate or the core crate).
pub fn is_cswap_target(target: &str) -> bool {
    target == "cswap" || target.starts_with("cswap::") || target.starts_with("cswap_core")
}

/// The Python level name of a record (`logging.WARNING` prints `WARNING`).
fn level_name(level: log::Level) -> &'static str {
    match level {
        log::Level::Error => "ERROR",
        log::Level::Warn => "WARNING",
        log::Level::Info => "INFO",
        log::Level::Debug | log::Level::Trace => "DEBUG",
    }
}

/// The CLI's logger: a lazily opened rotating file, plus stderr in debug mode.
pub struct CliLogger {
    env: Env,
    path: PathBuf,
    debug: bool,
    file: Mutex<Option<File>>,
}

impl CliLogger {
    /// A logger writing `log_dir/claude-swap.log`. Creates nothing.
    pub fn new(env: Env, log_dir: &Path, debug: bool) -> Self {
        CliLogger {
            env,
            path: log_dir.join(LOG_FILENAME),
            debug,
            file: Mutex::new(None),
        }
    }

    /// The log file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The most verbose level kept: DEBUG with `--debug`, else INFO.
    pub fn level(&self) -> log::LevelFilter {
        if self.debug {
            log::LevelFilter::Debug
        } else {
            log::LevelFilter::Info
        }
    }

    /// Whether records also go to stderr.
    pub fn echoes_to_stderr(&self) -> bool {
        self.debug
    }

    /// `%(asctime)s - %(levelname)s - %(message)s`, with Python's default
    /// `asctime` (`2026-01-01 12:00:00,123`, local time).
    fn file_line(&self, level: log::Level, message: &str) -> String {
        let now: chrono::DateTime<chrono::Local> = self.env.clock.now().into();
        format!(
            "{} - {} - {message}\n",
            now.format("%Y-%m-%d %H:%M:%S,%3f"),
            level_name(level)
        )
    }

    /// Append one formatted line, opening (and creating the directory) on
    /// first use and rolling over first when the line would reach the limit.
    fn write_file(&self, line: &str) -> std::io::Result<()> {
        let mut slot = self.file.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(self.open()?);
        }
        let size = slot
            .as_ref()
            .map_or(Ok(0), |f| f.metadata().map(|m| m.len()))?;
        if size + line.len() as u64 >= MAX_BYTES && self.path.is_file() {
            *slot = None;
            self.rollover()?;
            *slot = Some(self.open()?);
        }
        if let Some(file) = slot.as_mut() {
            file.write_all(line.as_bytes())?;
            file.flush()?;
        }
        Ok(())
    }

    fn open(&self) -> std::io::Result<File> {
        self.env
            .check_write(&self.path)
            .map_err(std::io::Error::other)?;
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
    }

    fn rotated(&self, n: u32) -> PathBuf {
        let mut name = self.path.as_os_str().to_owned();
        name.push(format!(".{n}"));
        PathBuf::from(name)
    }

    /// `RotatingFileHandler.doRollover`: `.2` → `.3`, `.1` → `.2`, the file →
    /// `.1`, the oldest dropped.
    fn rollover(&self) -> std::io::Result<()> {
        for n in (1..BACKUP_COUNT).rev() {
            let src = self.rotated(n);
            let dst = self.rotated(n + 1);
            if src.exists() {
                self.env.check_write(&dst).map_err(std::io::Error::other)?;
                if dst.exists() {
                    std::fs::remove_file(&dst)?;
                }
                std::fs::rename(&src, &dst)?;
            }
        }
        let first = self.rotated(1);
        self.env
            .check_write(&first)
            .map_err(std::io::Error::other)?;
        if first.exists() {
            std::fs::remove_file(&first)?;
        }
        std::fs::rename(&self.path, &first)
    }
}

impl log::Log for CliLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        is_cswap_target(metadata.target()) && metadata.level() <= self.level()
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let message = record.args().to_string();
        // A log write never fails the command (Python's handler reports its
        // own errors and carries on).
        let _ = self.write_file(&self.file_line(record.level(), &message));
        if self.debug {
            let _ = writeln!(
                std::io::stderr(),
                "{}: {message}",
                level_name(record.level())
            );
        }
    }

    fn flush(&self) {
        if let Some(f) = self.file.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            let _ = f.flush();
        }
    }
}

/// Install the process-wide logger (`setup_logging`). A second call keeps the
/// first logger.
pub fn install(env: &Env, log_dir: &Path, debug: bool) {
    let logger = CliLogger::new(env.clone(), log_dir, debug);
    let level = logger.level();
    // One logger for the life of the process.
    if log::set_logger(Box::leak(Box::new(logger))).is_ok() {
        log::set_max_level(level);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cswap_core::Platform;
    use log::Log;

    fn record<'a>(
        target: &'a str,
        level: log::Level,
        args: std::fmt::Arguments<'a>,
    ) -> log::Record<'a> {
        log::Record::builder()
            .target(target)
            .level(level)
            .args(args)
            .build()
    }

    fn setup() -> (tempfile::TempDir, Env) {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        (tmp, env)
    }

    #[test]
    fn setup_does_not_create_dir() {
        let (tmp, env) = setup();
        let log_dir = tmp.path().join("should-not-exist");
        let logger = CliLogger::new(env, &log_dir, false);
        assert!(!log_dir.exists());
        assert_eq!(logger.path(), log_dir.join("claude-swap.log"));
    }

    #[test]
    fn dir_is_created_on_first_log() {
        let (tmp, env) = setup();
        let log_dir = tmp.path().join("lazy");
        let logger = CliLogger::new(env, &log_dir, false);
        assert!(!log_dir.exists());
        logger.log(&record(
            "cswap_core::switcher",
            log::Level::Warn,
            format_args!("trigger"),
        ));
        logger.flush();
        assert!(log_dir.is_dir());
        let text = std::fs::read_to_string(log_dir.join("claude-swap.log")).unwrap();
        assert!(text.ends_with(" - WARNING - trigger\n"), "{text:?}");
        // `2026-01-01 00:00:00,000` in some local time zone.
        let stamp = text.split(" - ").next().unwrap();
        assert_eq!(stamp.len(), 23);
        assert_eq!(&stamp[19..20], ",");
    }

    #[test]
    fn debug_adds_console_output_and_lowers_the_level() {
        let (tmp, env) = setup();
        let logger = CliLogger::new(env.clone(), &tmp.path().join("dbg"), true);
        assert_eq!(logger.level(), log::LevelFilter::Debug);
        assert!(logger.echoes_to_stderr());
        let quiet = CliLogger::new(env, &tmp.path().join("q"), false);
        assert_eq!(quiet.level(), log::LevelFilter::Info);
        assert!(!quiet.echoes_to_stderr());
    }

    #[test]
    fn info_mode_drops_debug_records() {
        let (tmp, env) = setup();
        let log_dir = tmp.path().join("info");
        let logger = CliLogger::new(env, &log_dir, false);
        logger.log(&record(
            "cswap_core::x",
            log::Level::Debug,
            format_args!("hidden"),
        ));
        assert!(!log_dir.exists());
        logger.log(&record(
            "cswap_core::x",
            log::Level::Info,
            format_args!("shown"),
        ));
        let text = std::fs::read_to_string(log_dir.join(LOG_FILENAME)).unwrap();
        assert!(text.contains(" - INFO - shown"));
        assert!(!text.contains("hidden"));
    }

    #[test]
    fn only_cswap_targets_are_kept_even_in_debug() {
        let (tmp, env) = setup();
        let log_dir = tmp.path().join("t");
        let logger = CliLogger::new(env, &log_dir, true);
        for target in ["ureq::unversioned", "rustls::client", "ureq_proto"] {
            for level in [log::Level::Trace, log::Level::Debug, log::Level::Error] {
                logger.log(&record(target, level, format_args!("raw exchange")));
            }
        }
        assert!(!log_dir.exists());
        logger.log(&record("cswap", log::Level::Debug, format_args!("mine")));
        let text = std::fs::read_to_string(log_dir.join(LOG_FILENAME)).unwrap();
        assert!(text.contains(" - DEBUG - mine"));
        assert!(!text.contains("raw exchange"));
        assert!(is_cswap_target("cswap_core::oauth"));
        assert!(is_cswap_target("cswap::logging"));
        assert!(!is_cswap_target("cswapper"));
    }

    #[test]
    fn rolls_over_at_the_limit_keeping_three() {
        let (tmp, env) = setup();
        let log_dir = tmp.path().join("rot");
        let logger = CliLogger::new(env, &log_dir, false);
        let big = "x".repeat(600 * 1024);
        for i in 0..6 {
            logger.log(&record("cswap", log::Level::Info, format_args!("{i}{big}")));
        }
        let base = log_dir.join(LOG_FILENAME);
        let first_char = |p: &Path| {
            let text = std::fs::read_to_string(p).unwrap();
            text.split(" - INFO - ")
                .nth(1)
                .unwrap()
                .chars()
                .next()
                .unwrap()
        };
        // Each record is over half the limit, so every record starts a file.
        assert_eq!(first_char(&base), '5');
        assert_eq!(first_char(&logger.rotated(1)), '4');
        assert_eq!(first_char(&logger.rotated(2)), '3');
        assert_eq!(first_char(&logger.rotated(3)), '2');
        assert!(!logger.rotated(4).exists());
    }

    #[test]
    fn a_write_outside_the_sandbox_is_refused_quietly() {
        let (_tmp, env) = setup();
        let outside = tempfile::tempdir().unwrap();
        let log_dir = outside.path().join("escape");
        let logger = CliLogger::new(env, &log_dir, false);
        logger.log(&record("cswap", log::Level::Error, format_args!("x")));
        assert!(!log_dir.exists());
    }
}
