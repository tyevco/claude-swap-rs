//! Detect running Claude Code instances. Ports `process_detection.py`.
//!
//! Reads session records (`<config home>/sessions/<pid>.json`) and IDE lockfiles
//! (`<config home>/ide/<port>.lock`) to tell which Claude Code instances are
//! running: the same files Claude Code itself uses.
//!
//! A session record names a pid, and the OS recycles pids: once the claude that
//! wrote the record is gone, the number can belong to anything. The record also
//! carries claude's reading of its own start (`procStart`): on Linux the
//! `/proc/<pid>/stat` start time in clock ticks since boot, fixed for the
//! process's lifetime, and elsewhere `ps -o lstart`, a wall-clock time. Only the
//! latter needs slack ([`PID_REUSE_SLACK_S`]), for the small clock steps that
//! move a `ps` start time on some platforms.
//!
//! Everything that asks the operating system about a pid goes through a
//! [`ProcessProbe`], so the decisions here are testable without real processes.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{Map, Value};

use crate::spawn;
use crate::{Env, Platform, paths};

/// Slack, in seconds, for a `ps -o lstart` start time read after a clock step.
pub const PID_REUSE_SLACK_S: i64 = 120;

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

const PS_TIMEOUT: Duration = Duration::from_secs(5);

/// A running Claude Code session from `<config home>/sessions/<pid>.json`.
///
/// A field of the wrong type in the record reads as its default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeSession {
    pub pid: i64,
    pub session_id: String,
    pub cwd: String,
    /// Epoch milliseconds.
    pub started_at: i64,
    /// "interactive", "bg", "daemon", "daemon-worker".
    pub kind: String,
    /// "cli", "claude-vscode", "claude-desktop", "sdk-cli", "mcp".
    pub entrypoint: String,
    /// "busy", "idle", "waiting".
    pub status: Option<String>,
}

/// A running IDE instance from `<config home>/ide/<port>.lock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdeInstance {
    /// From the file name.
    pub port: i64,
    pub pid: i64,
    /// "Visual Studio Code", "Cursor", "Windsurf".
    pub ide_name: String,
    pub workspace_folders: Vec<String>,
}

/// The Claude config directory, respecting `CLAUDE_CONFIG_DIR`.
pub fn get_claude_dir(env: &Env) -> PathBuf {
    paths::claude_config_home(env)
}

/// What this module asks the operating system about a pid.
pub trait ProcessProbe {
    /// Whether a process with this pid is running (see [`is_pid_alive`]).
    fn is_alive(&self, pid: i64) -> bool;
    /// The text of `/proc/<pid>/stat`, or `None` when unreadable.
    fn proc_stat(&self, pid: i64) -> Option<String>;
    /// `ps -o <columns>` for `pid`, trimmed, or `None` when unknowable.
    fn ps(&self, pid: i64, columns: &[&str]) -> Option<String>;
}

/// The real operating system.
#[derive(Debug, Clone, Copy)]
pub struct SystemProbe {
    pub platform: Platform,
}

impl SystemProbe {
    pub fn new(env: &Env) -> Self {
        SystemProbe {
            platform: env.platform,
        }
    }
}

impl ProcessProbe for SystemProbe {
    fn is_alive(&self, pid: i64) -> bool {
        is_pid_alive(pid)
    }

    fn proc_stat(&self, pid: i64) -> Option<String> {
        let bytes = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// POSIX only, under `LC_ALL=C TZ=UTC` like claude's own reading. Windows
    /// and every failure answer `None`: not knowing must never be read as "not
    /// the recorded process".
    fn ps(&self, pid: i64, columns: &[&str]) -> Option<String> {
        if self.platform == Platform::Windows {
            return None;
        }
        let out = spawn::run(&mut ps_command(pid, columns), None, PS_TIMEOUT).ok()?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let text = stdout.trim();
        if out.code() != 0 || text.is_empty() {
            return None;
        }
        Some(text.to_owned())
    }
}

/// `ps -o <c1>=,<c2>= -p <pid>` under `LC_ALL=C TZ=UTC`, on top of the
/// inherited environment.
fn ps_command(pid: i64, columns: &[&str]) -> Command {
    let spec = columns
        .iter()
        .map(|c| format!("{c}="))
        .collect::<Vec<_>>()
        .join(",");
    let mut cmd = Command::new("ps");
    cmd.args(["-o", &spec, "-p", &pid.to_string()])
        .env("LC_ALL", "C")
        .env("TZ", "UTC");
    cmd
}

/// Whether a process with this pid is running.
///
/// POSIX: `kill(pid, 0)`, where EPERM means the process exists but belongs to
/// someone else. Windows: `OpenProcess` with `PROCESS_QUERY_LIMITED_INFORMATION`.
/// A pid of 1 or less, or one outside the platform's pid range, is never alive.
pub fn is_pid_alive(pid: i64) -> bool {
    if pid <= 1 {
        return false;
    }
    is_pid_alive_os(pid)
}

#[cfg(unix)]
fn is_pid_alive_os(pid: i64) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 performs only the existence and permission checks.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
fn is_pid_alive_os(pid: i64) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: OpenProcess returns a handle we own or null; we close any handle.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32);
        if handle.is_null() {
            return false;
        }
        CloseHandle(handle);
    }
    true
}

#[cfg(not(any(unix, windows)))]
fn is_pid_alive_os(_pid: i64) -> bool {
    false
}

/// A pid the platform's liveness call cannot take: Python's `os.kill` raises
/// `OverflowError` past a C `pid_t`, which makes the record unreadable. On
/// Windows such a pid is simply not alive.
fn pid_out_of_range(pid: i64) -> bool {
    cfg!(unix) && pid > i64::from(i32::MAX)
}

/// Epoch seconds at which `pid` started, or `None` when unknowable.
///
/// Read the way claude stamps `procStart` into its record, `ps -o lstart=`
/// under `LC_ALL=C TZ=UTC`, so the two agree to the second for the same process.
pub fn process_started_at(probe: &dyn ProcessProbe, pid: i64) -> Option<i64> {
    lstart_seconds(&probe.ps(pid, &["lstart"])?)
}

/// `Wed Sep  2 20:35:59 2026`, the `ps -o lstart` format under
/// `LC_ALL=C TZ=UTC`, as epoch seconds; `None` when it is not that format.
/// Parsed by hand so month names never depend on a locale.
pub fn lstart_seconds(text: &str) -> Option<i64> {
    let parts: Vec<&str> = text.split_whitespace().collect();
    let [_, month, day, clock, year] = parts[..] else {
        return None;
    };
    let month = MONTHS.iter().position(|m| *m == month)? as i64 + 1;
    let clock: Vec<&str> = clock.split(':').collect();
    let [h, m, s] = clock[..] else {
        return None;
    };
    let (h, m, s): (i64, i64, i64) = (h.parse().ok()?, m.parse().ok()?, s.parse().ok()?);
    let (day, year): (i64, i64) = (day.parse().ok()?, year.parse().ok()?);
    // `calendar.timegm` goes through `datetime.date(year, month, 1)`, so only
    // the year is range-checked; day and clock fields just add up.
    if !(1..=9999).contains(&year) {
        return None;
    }
    let days = days_from_civil(year, month) + day - 1;
    Some(days * 86400 + h * 3600 + m * 60 + s)
}

/// Days from 1970-01-01 to the first of `month` in `year` (proleptic Gregorian).
fn days_from_civil(year: i64, month: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `/proc/<pid>/stat`'s start time, in clock ticks since boot, or `None` when
/// unreadable. Linux by construction: the file exists nowhere else.
pub fn process_start_ticks(probe: &dyn ProcessProbe, pid: i64) -> Option<String> {
    stat_start_ticks(&probe.proc_stat(pid)?)
}

/// Field 22 of a `/proc/<pid>/stat` line, as the string claude stamps into
/// `procStart`. The command name sits in parentheses before the numeric fields
/// and may itself contain spaces or parentheses, so the fields are counted from
/// the last closing one.
pub fn stat_start_ticks(text: &str) -> Option<String> {
    let rest = match text.rfind(')') {
        Some(i) => &text[i + 1..],
        None => text,
    };
    let field = rest.split_whitespace().nth(19)?;
    is_digits(field).then(|| field.to_owned())
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())
}

/// Whether the process at `pid` looks like a claude, or `None` when unknowable.
///
/// Judged from `ps -o comm=,args=`: the native binary and the symlink to it are
/// named `claude`, and an npm install runs `cli.js` out of a `claude-code`
/// package directory.
pub fn process_is_claude(probe: &dyn ProcessProbe, pid: i64) -> Option<bool> {
    let text = probe.ps(pid, &["comm", "args"])?;
    Some(text.to_lowercase().contains("claude"))
}

/// Is the live process at `pid` the one that wrote a record stamped
/// `proc_start`, claude's reading of its own start?
///
/// On Linux the stamp is the `/proc/<pid>/stat` start time in clock ticks since
/// boot, which a process keeps for life and no two processes at one pid share,
/// so equality is the whole test and no clock domain is involved. Elsewhere it
/// is `ps -o lstart`, a wall-clock time: a recycled pid belongs to a process
/// that started after the recorded claude did, and only that direction
/// disqualifies, and only a stranger. Some `ps` builds derive every start time
/// from a boot time that moves with each wall-clock step (a WSL2 resume
/// re-syncing the clock steps it by the whole sleep), so a live session can
/// read as younger than its own record; a claude at the pid is kept either way,
/// and a pid genuinely recycled by another claude lingers only for that
/// process's lifetime. Everything unknowable (Windows, whose stamp is a
/// FILETIME with no `/proc` to check it against, `ps` unavailable, an unstamped
/// or unparseable record) passes, because "cannot tell" must never turn a live
/// session into "nobody there".
pub fn pid_matches_record(probe: &dyn ProcessProbe, pid: i64, proc_start: Option<&str>) -> bool {
    let Some(proc_start) = proc_start.filter(|s| !s.is_empty()) else {
        return true;
    };
    if is_digits(proc_start) {
        return match process_start_ticks(probe, pid) {
            None => true,
            Some(ticks) => ticks == proc_start,
        };
    }
    let Some(recorded) = lstart_seconds(proc_start) else {
        return true;
    };
    match process_started_at(probe, pid) {
        None => true,
        Some(started) if started <= recorded + PID_REUSE_SLACK_S => true,
        Some(_) => process_is_claude(probe, pid) != Some(false),
    }
}

/// Python truthiness of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// A record's `pid` as Python would use it: `Ok(pid)` to test for liveness,
/// `Err(())` where Python raises (the record is unreadable). A pid of 1 or
/// less of any numeric type is just "not alive"; a boolean is the int it is in
/// Python. An integer too large for `i64` reads as `i64::MAX`.
fn record_pid(v: &Value) -> Result<i64, ()> {
    match v {
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else if n.is_u64() {
                Ok(i64::MAX)
            } else {
                // A float: `pid <= 1` answers before the type matters, and
                // past that the liveness call refuses it (a TypeError on POSIX,
                // a swallowed ctypes error on Windows, so not alive there).
                let f = n.as_f64().unwrap_or(f64::NAN);
                if f <= 1.0 || cfg!(windows) {
                    Ok(0)
                } else {
                    Err(())
                }
            }
        }
        _ => Err(()),
    }
}

fn str_field(data: &Map<String, Value>, key: &str) -> String {
    data.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Does a directory entry name match `*.<ext>`? Case-insensitive on Windows and
/// case-sensitive elsewhere, as `PurePath.match` is.
fn has_extension(name: &str, ext: &str) -> bool {
    if cfg!(windows) {
        name.to_lowercase().ends_with(&ext.to_lowercase())
    } else {
        name.ends_with(ext)
    }
}

/// Live sessions, and how many records could NOT be read.
///
/// A record counts as live only when its pid is alive AND still belongs to the
/// claude that wrote it ([`pid_matches_record`]): a crashed claude leaves its
/// record behind, and the OS can hand the number to something else.
///
/// Two kinds of caller read this directory and they need opposite things from
/// an unparseable record:
///
/// - A SCAN (a listing, a status display) wants it skipped. One bad file must
///   not take out the whole listing.
/// - A GUARD wants to know. "0 live" and "0 readable" are the same list, and
///   only the first is safe to act on: the callers gate the bootstrap (which
///   deletes a profile's Keychain entry and overwrites `.credentials.json`) and
///   account removal, so reading "could not tell" as "nobody there" runs them
///   underneath a live instance.
///
/// So the count is returned rather than swallowed, and [`list_sessions`] is the
/// scan-shaped view that drops it.
///
/// A sessions directory that cannot be listed, or whose stat fails because the
/// profile root cannot be traversed, contributes exactly 1, which makes the
/// count a lower bound on the records at stake rather than a tally of them;
/// every caller only asks whether it is zero.
///
/// A MISSING directory is the one scan failure that counts 0: a profile that
/// has never been run holds no records, and refusing on it would block every
/// guarded step against it permanently.
pub fn scan_sessions(env: &Env, claude_dir: Option<&Path>) -> (Vec<ClaudeSession>, usize) {
    let dir = claude_dir.map_or_else(|| get_claude_dir(env), Path::to_path_buf);
    scan_sessions_with(&SystemProbe::new(env), &dir)
}

/// [`scan_sessions`] over `claude_dir` with an explicit probe.
pub fn scan_sessions_with(
    probe: &dyn ProcessProbe,
    claude_dir: &Path,
) -> (Vec<ClaudeSession>, usize) {
    let sessions_dir = claude_dir.join("sessions");
    let paths = match list_matching(&sessions_dir, ".json") {
        Ok(p) => p,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return (Vec::new(), 0),
        Err(e) => {
            log::debug!(
                "Cannot list session directory {}: {e}",
                sessions_dir.display()
            );
            return (Vec::new(), 1);
        }
    };

    let mut sessions = Vec::new();
    let mut unreadable = 0;
    for path in paths {
        match read_session(probe, &path) {
            Ok(Some(s)) => sessions.push(s),
            Ok(None) => {}
            Err(reason) => {
                unreadable += 1;
                log::debug!("Skipping session file {}: {reason}", path.display());
            }
        }
    }
    (sessions, unreadable)
}

/// Entries of `dir` whose name ends in `ext`. Errors from the listing itself
/// are returned, never swallowed.
fn list_matching(dir: &Path, ext: &str) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if has_extension(&entry.file_name().to_string_lossy(), ext) {
            out.push(entry.path());
        }
    }
    Ok(out)
}

fn read_json_object(path: &Path) -> Result<Map<String, Value>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    match serde_json::from_str(&text).map_err(|e| e.to_string())? {
        Value::Object(map) => Ok(map),
        _ => Err("not a JSON object".into()),
    }
}

/// One record: `Ok(Some)` live, `Ok(None)` dead or recycled, `Err` unreadable.
fn read_session(probe: &dyn ProcessProbe, path: &Path) -> Result<Option<ClaudeSession>, String> {
    let data = read_json_object(path)?;
    let pid = record_pid(data.get("pid").ok_or("no pid")?).map_err(|()| "bad pid")?;
    if pid > 1 && pid_out_of_range(pid) {
        return Err("pid out of range".into());
    }
    if !probe.is_alive(pid) {
        return Ok(None);
    }
    let proc_start = match data.get("procStart") {
        None => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(v) if !truthy(v) => None,
        Some(_) => return Err("procStart is not a string".into()),
    };
    if !pid_matches_record(probe, pid, proc_start) {
        log::debug!(
            "Skipping session file {}: pid {pid} was recycled",
            path.display()
        );
        return Ok(None);
    }
    Ok(Some(ClaudeSession {
        pid,
        session_id: str_field(&data, "sessionId"),
        cwd: str_field(&data, "cwd"),
        started_at: data.get("startedAt").and_then(Value::as_i64).unwrap_or(0),
        kind: str_field(&data, "kind"),
        entrypoint: str_field(&data, "entrypoint"),
        status: data
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned),
    }))
}

/// Live sessions. A record that cannot be read is SKIPPED.
///
/// SCAN USE ONLY. The list cannot tell "no live sessions" from "no readable
/// records", so anything gating a destructive step must call [`scan_sessions`]
/// and treat a non-zero count as live.
pub fn list_sessions(env: &Env, claude_dir: Option<&Path>) -> Vec<ClaudeSession> {
    scan_sessions(env, claude_dir).0
}

/// IDE lockfiles whose process is alive. Unreadable lockfiles are skipped.
pub fn list_ide_instances(env: &Env, claude_dir: Option<&Path>) -> Vec<IdeInstance> {
    let dir = claude_dir.map_or_else(|| get_claude_dir(env), Path::to_path_buf);
    list_ide_instances_with(&SystemProbe::new(env), &dir)
}

/// [`list_ide_instances`] over `claude_dir` with an explicit probe.
pub fn list_ide_instances_with(probe: &dyn ProcessProbe, claude_dir: &Path) -> Vec<IdeInstance> {
    let ide_dir = claude_dir.join("ide");
    if !ide_dir.is_dir() {
        return Vec::new();
    }
    let Ok(paths) = list_matching(&ide_dir, ".lock") else {
        return Vec::new();
    };
    let mut instances = Vec::new();
    for path in paths {
        match read_ide_lock(probe, &path) {
            Ok(Some(i)) => instances.push(i),
            Ok(None) => {}
            Err(reason) => log::debug!("Skipping IDE lockfile {}: {reason}", path.display()),
        }
    }
    instances
}

fn read_ide_lock(probe: &dyn ProcessProbe, path: &Path) -> Result<Option<IdeInstance>, String> {
    let data = read_json_object(path)?;
    let pid = match data.get("pid") {
        None | Some(Value::Null) => return Ok(None),
        Some(v) => record_pid(v).map_err(|()| "bad pid")?,
    };
    if pid > 1 && pid_out_of_range(pid) {
        return Err("pid out of range".into());
    }
    if !probe.is_alive(pid) {
        return Ok(None);
    }
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let port: i64 = stem.trim().parse().map_err(|_| "port is not a number")?;
    let workspace_folders = match data.get("workspaceFolders") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    };
    Ok(Some(IdeInstance {
        port,
        pid,
        ide_name: data
            .get("ideName")
            .and_then(Value::as_str)
            .unwrap_or("Unknown IDE")
            .to_owned(),
        workspace_folders,
    }))
}

/// All running Claude Code sessions and IDE instances.
pub fn get_running_instances(
    env: &Env,
    claude_dir: Option<&Path>,
) -> (Vec<ClaudeSession>, Vec<IdeInstance>) {
    let dir = claude_dir.map_or_else(|| get_claude_dir(env), Path::to_path_buf);
    let probe = SystemProbe::new(env);
    (
        scan_sessions_with(&probe, &dir).0,
        list_ide_instances_with(&probe, &dir),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;
    use std::collections::HashMap;

    const LSTART: &str = "Wed Sep  2 20:35:59 2026";
    const LSTART_S: i64 = 1_788_381_359;
    const TICKS: &str = "11485";

    fn stat() -> String {
        format!(
            "4242 (claude) S 1 4242 4242 0 -1 4194560 1234 0 0 0 10 5 0 0 20 0 8 0 \
             {TICKS} 123456789 4321 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 0 \
             17 3 0 0 0 0 0 0 0 0 0 0 0 0 0\n"
        )
    }

    /// A probe answering from closures; `ps` calls are recorded.
    #[derive(Default)]
    struct Fake {
        alive: Option<Box<dyn Fn(i64) -> bool>>,
        stat: Option<Box<dyn Fn(i64) -> Option<String>>>,
        lstart: Option<Box<dyn Fn(i64) -> Option<String>>>,
        comm: Option<Box<dyn Fn(i64) -> Option<String>>>,
        ps_calls: RefCell<Vec<String>>,
    }

    impl ProcessProbe for Fake {
        fn is_alive(&self, pid: i64) -> bool {
            self.alive.as_ref().is_some_and(|f| pid > 1 && f(pid))
        }
        fn proc_stat(&self, pid: i64) -> Option<String> {
            self.stat.as_ref().and_then(|f| f(pid))
        }
        fn ps(&self, pid: i64, columns: &[&str]) -> Option<String> {
            let spec = columns.join(",");
            self.ps_calls.borrow_mut().push(spec.clone());
            let f = if spec == "lstart" {
                &self.lstart
            } else {
                &self.comm
            };
            f.as_ref().and_then(|f| f(pid))
        }
    }

    fn alive() -> Fake {
        Fake {
            alive: Some(Box::new(|_| true)),
            ..Fake::default()
        }
    }

    // --- get_claude_dir ---

    #[test]
    fn claude_dir_defaults_and_respects_env() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        assert_eq!(get_claude_dir(&env), env.home.join(".claude"));
        let env = env.with_var("CLAUDE_CONFIG_DIR", tmp.path());
        assert_eq!(get_claude_dir(&env), tmp.path());
    }

    // --- is_pid_alive ---

    #[test]
    fn current_process_is_alive() {
        assert!(is_pid_alive(i64::from(std::process::id())));
    }

    #[test]
    fn invalid_pids_are_not_alive() {
        for pid in [0, 1, -1, i64::MIN] {
            assert!(!is_pid_alive(pid));
        }
    }

    #[cfg(unix)]
    #[test]
    fn eperm_means_alive() {
        // SAFETY: plain getter.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        // A root-owned process other than pid 1, which a non-root caller may
        // not signal: kill(pid, 0) answers EPERM for it.
        let out = spawn::run(
            Command::new("ps").args(["-o", "pid=", "-U", "0"]),
            None,
            PS_TIMEOUT,
        );
        let Ok(out) = out else { return };
        let root_pid = String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .filter_map(|p| p.parse::<i64>().ok())
            .find(|p| *p > 1);
        if let Some(pid) = root_pid {
            // SAFETY: signal 0 only checks existence and permission.
            let r = unsafe { libc::kill(pid as libc::pid_t, 0) };
            if r != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) {
                assert!(is_pid_alive(pid));
            }
        }
    }

    // --- lstart / stat parsing ---

    #[test]
    fn parses_ps_lstart() {
        assert_eq!(lstart_seconds(LSTART), Some(LSTART_S));
        assert_eq!(lstart_seconds("Thu Jan  1 00:00:00 1970"), Some(0));
        assert_eq!(
            lstart_seconds("Tue Nov 14 22:13:20 2023"),
            Some(1_700_000_000)
        );
    }

    #[test]
    fn lstart_rejects_garbage() {
        for text in [
            "",
            "abc",
            "Wed Sep 2 20:35 2026",
            "Wed Foo  2 20:35:59 2026",
            "Wed Sep  2 20:35:59",
            "Wed Sep  2 20:35:xx 2026",
        ] {
            assert_eq!(lstart_seconds(text), None, "{text:?}");
        }
    }

    #[test]
    fn stat_reads_field_22() {
        assert_eq!(stat_start_ticks(&stat()).as_deref(), Some(TICKS));
        let odd = stat().replace("(claude)", "(my (odd) name)");
        assert_eq!(stat_start_ticks(&odd).as_deref(), Some(TICKS));
    }

    #[test]
    fn stat_rejects_garbage() {
        for text in [
            String::new(),
            "4242 (claude) S 1 2 3".into(),
            stat().replace(TICKS, "x"),
        ] {
            assert_eq!(stat_start_ticks(&text), None, "{text:?}");
        }
    }

    #[test]
    fn process_start_ticks_reads_the_probe() {
        let p = Fake {
            stat: Some(Box::new(|pid| (pid == 4242).then(stat))),
            ..Fake::default()
        };
        assert_eq!(process_start_ticks(&p, 4242).as_deref(), Some(TICKS));
        assert_eq!(process_start_ticks(&p, 1), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn own_process_matches_proc_self() {
        let tmp = tempfile::tempdir().unwrap();
        let probe = SystemProbe::new(&Env::sandbox(tmp.path(), Platform::Linux));
        let expected = stat_start_ticks(&std::fs::read_to_string("/proc/self/stat").unwrap());
        assert_eq!(
            process_start_ticks(&probe, i64::from(std::process::id())),
            expected
        );
    }

    // --- process_started_at ---

    #[test]
    fn windows_ps_is_unknowable() {
        let probe = SystemProbe {
            platform: Platform::Windows,
        };
        assert_eq!(probe.ps(1234, &["lstart"]), None);
        assert_eq!(process_started_at(&probe, 1234), None);
    }

    #[test]
    fn unknowable_or_garbage_lstart_is_unknowable() {
        let p = Fake::default();
        assert_eq!(process_started_at(&p, 1234), None);
        let p = Fake {
            lstart: Some(Box::new(|_| Some("??".into()))),
            ..Fake::default()
        };
        assert_eq!(process_started_at(&p, 1234), None);
    }

    #[test]
    fn reads_lstart_the_way_claude_does() {
        let p = Fake {
            lstart: Some(Box::new(|_| Some(LSTART.into()))),
            ..Fake::default()
        };
        assert_eq!(process_started_at(&p, 1234), Some(LSTART_S));
        let cmd = ps_command(1234, &["lstart"]);
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, ["-o", "lstart=", "-p", "1234"]);
        assert_eq!(cmd.get_program(), "ps");
        let envs: HashMap<_, _> = cmd.get_envs().collect();
        assert_eq!(envs[std::ffi::OsStr::new("LC_ALL")], Some("C".as_ref()));
        assert_eq!(envs[std::ffi::OsStr::new("TZ")], Some("UTC".as_ref()));
        let cmd = ps_command(1234, &["comm", "args"]);
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, ["-o", "comm=,args=", "-p", "1234"]);
    }

    #[cfg(unix)]
    #[test]
    fn own_process_started_in_the_past() {
        let probe = SystemProbe {
            platform: Platform::Linux,
        };
        let started = process_started_at(&probe, i64::from(std::process::id())).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert!(started <= now);
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_pid_reads_as_unknowable_from_real_ps() {
        let probe = SystemProbe {
            platform: Platform::Linux,
        };
        assert_eq!(process_started_at(&probe, i64::from(i32::MAX)), None);
    }

    // --- process_is_claude ---

    #[test]
    fn process_is_claude_judges_comm_and_args() {
        assert_eq!(process_is_claude(&Fake::default(), 1234), None);
        for (line, expected) in [
            ("claude           claude --resume 2d6cbe5d", true),
            (
                "node             node /usr/lib/node_modules/@anthropic-ai/claude-code/cli.js",
                true,
            ),
            (
                "2.1.258          /home/u/.local/share/claude/versions/2.1.258",
                true,
            ),
            ("vim              vim notes.md", false),
        ] {
            let p = Fake {
                comm: Some(Box::new(move |_| Some(line.into()))),
                ..Fake::default()
            };
            assert_eq!(process_is_claude(&p, 1234), Some(expected), "{line}");
            assert_eq!(*p.ps_calls.borrow(), ["comm,args"]);
        }
    }

    // --- pid_matches_record ---

    fn probe_started(started: Option<i64>, is_claude: Option<bool>) -> Fake {
        Fake {
            lstart: Some(Box::new(move |_| {
                started.map(|s| {
                    chrono::DateTime::from_timestamp(s, 0)
                        .unwrap()
                        .format("%a %b %e %H:%M:%S %Y")
                        .to_string()
                })
            })),
            comm: Some(Box::new(move |_| {
                is_claude.map(|c| if c { "claude claude" } else { "vim vim" }.into())
            })),
            ..Fake::default()
        }
    }

    #[test]
    fn unstamped_or_garbage_record_passes_without_asking() {
        for proc_start in [None, Some(""), Some("garbage")] {
            let p = Fake::default();
            assert!(pid_matches_record(&p, 1234, proc_start));
            assert!(p.ps_calls.borrow().is_empty());
        }
    }

    #[test]
    fn unknowable_start_passes() {
        let p = probe_started(None, Some(false));
        assert!(pid_matches_record(&p, 1234, Some(LSTART)));
        assert_eq!(*p.ps_calls.borrow(), ["lstart"]);
    }

    #[test]
    fn start_ticks_decide_alone() {
        let same = Fake {
            stat: Some(Box::new(|_| Some(stat()))),
            ..Fake::default()
        };
        assert!(pid_matches_record(&same, 1234, Some(TICKS)));
        let other = Fake {
            stat: Some(Box::new(|_| Some(stat().replace(TICKS, "998877")))),
            ..Fake::default()
        };
        assert!(!pid_matches_record(&other, 1234, Some(TICKS)));
        assert!(same.ps_calls.borrow().is_empty());
        assert!(other.ps_calls.borrow().is_empty());
    }

    #[test]
    fn unreadable_ticks_pass() {
        assert!(pid_matches_record(
            &Fake::default(),
            1234,
            Some("134332352612628209")
        ));
    }

    #[test]
    fn process_not_younger_than_record_passes() {
        for started in [LSTART_S, LSTART_S - 3600, LSTART_S + PID_REUSE_SLACK_S / 2] {
            let p = probe_started(Some(started), Some(false));
            assert!(pid_matches_record(&p, 1234, Some(LSTART)));
            assert_eq!(*p.ps_calls.borrow(), ["lstart"], "is_claude not asked");
        }
    }

    #[test]
    fn younger_process_depends_on_identity() {
        let late = Some(LSTART_S + 86400);
        assert!(!pid_matches_record(
            &probe_started(late, Some(false)),
            1234,
            Some(LSTART)
        ));
        assert!(pid_matches_record(
            &probe_started(late, Some(true)),
            1234,
            Some(LSTART)
        ));
        assert!(pid_matches_record(
            &probe_started(late, None),
            1234,
            Some(LSTART)
        ));
    }

    // --- sessions ---

    fn write_session(dir: &Path, pid: i64, overrides: Value) -> PathBuf {
        let mut data = json!({
            "pid": pid,
            "sessionId": format!("session-{pid}"),
            "cwd": "/home/user/project",
            "startedAt": 1_700_000_000_000_i64,
            "kind": "interactive",
            "entrypoint": "cli",
        });
        for (k, v) in overrides.as_object().unwrap() {
            data[k] = v.clone();
        }
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(format!("{pid}.json"));
        std::fs::write(&path, data.to_string()).unwrap();
        path
    }

    fn pids(sessions: &[ClaudeSession]) -> Vec<i64> {
        let mut p: Vec<_> = sessions.iter().map(|s| s.pid).collect();
        p.sort();
        p
    }

    #[test]
    fn reads_valid_sessions_and_filters_dead_pids() {
        let tmp = tempfile::tempdir().unwrap();
        let sd = tmp.path().join("sessions");
        write_session(&sd, 1001, json!({"entrypoint": "cli"}));
        write_session(&sd, 1002, json!({"entrypoint": "claude-vscode"}));
        assert_eq!(
            pids(&scan_sessions_with(&alive(), tmp.path()).0),
            [1001, 1002]
        );
        let p = Fake {
            alive: Some(Box::new(|pid| pid == 1001)),
            ..Fake::default()
        };
        let (sessions, unreadable) = scan_sessions_with(&p, tmp.path());
        assert_eq!((pids(&sessions), unreadable), (vec![1001], 0));
    }

    #[test]
    fn filters_recycled_pids() {
        let tmp = tempfile::tempdir().unwrap();
        let sd = tmp.path().join("sessions");
        write_session(&sd, 1001, json!({"procStart": LSTART}));
        write_session(&sd, 1002, json!({"procStart": LSTART}));
        let mut p = probe_started(None, Some(false));
        p.alive = Some(Box::new(|_| true));
        p.lstart = Some(Box::new(|pid| {
            Some(
                if pid == 1002 {
                    LSTART
                } else {
                    "Thu Sep  3 20:35:59 2026"
                }
                .into(),
            )
        }));
        assert_eq!(pids(&scan_sessions_with(&p, tmp.path()).0), [1002]);
    }

    #[test]
    fn filters_recycled_pids_by_start_ticks() {
        let tmp = tempfile::tempdir().unwrap();
        let sd = tmp.path().join("sessions");
        write_session(&sd, 1001, json!({"procStart": TICKS}));
        write_session(&sd, 1002, json!({"procStart": TICKS}));
        let p = Fake {
            alive: Some(Box::new(|_| true)),
            stat: Some(Box::new(|pid| {
                Some(if pid == 1002 {
                    stat()
                } else {
                    stat().replace(TICKS, "998877")
                })
            })),
            ..Fake::default()
        };
        assert_eq!(pids(&scan_sessions_with(&p, tmp.path()).0), [1002]);
    }

    #[test]
    fn unknowable_start_time_keeps_session() {
        let tmp = tempfile::tempdir().unwrap();
        write_session(
            &tmp.path().join("sessions"),
            1001,
            json!({"procStart": LSTART}),
        );
        assert_eq!(pids(&scan_sessions_with(&alive(), tmp.path()).0), [1001]);
    }

    #[test]
    fn missing_sessions_dir_is_provably_no_records() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(scan_sessions_with(&alive(), tmp.path()), (vec![], 0));
    }

    #[test]
    fn corrupt_session_files_are_skipped_and_counted() {
        let deep = "[".repeat(2000) + &"]".repeat(2000);
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("invalid_json", b"not json{{{".to_vec()),
            ("invalid_utf8", b"\xff\xfe{\"pid\": 1}".to_vec()),
            ("json_nested_too_deep", deep.into_bytes()),
            ("json_is_an_array", b"[]".to_vec()),
            (
                "missing_pid",
                br#"{"sessionId": "abc", "cwd": "/tmp"}"#.to_vec(),
            ),
            ("pid_is_a_string", br#"{"pid": "1234"}"#.to_vec()),
            ("pid_is_null", br#"{"pid": null}"#.to_vec()),
            (
                "proc_start_is_a_number",
                br#"{"pid": 5000, "procStart": 7}"#.to_vec(),
            ),
        ];
        for (name, bytes) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let sd = tmp.path().join("sessions");
            std::fs::create_dir(&sd).unwrap();
            std::fs::write(sd.join("9999.json"), bytes).unwrap();
            assert_eq!(
                scan_sessions_with(&alive(), tmp.path()),
                (vec![], 1),
                "{name}"
            );
        }
    }

    #[test]
    fn pid_overflowing_a_pid_t_is_unreadable_on_posix() {
        let tmp = tempfile::tempdir().unwrap();
        let sd = tmp.path().join("sessions");
        std::fs::create_dir(&sd).unwrap();
        std::fs::write(sd.join("9999.json"), r#"{"pid": 2147483648}"#).unwrap();
        let real = Fake {
            alive: Some(Box::new(is_pid_alive)),
            ..Fake::default()
        };
        let expected = if cfg!(unix) { 1 } else { 0 };
        assert_eq!(scan_sessions_with(&real, tmp.path()), (vec![], expected));
        assert_eq!(list_ide_instances_with(&real, tmp.path()), vec![]);
    }

    #[test]
    fn low_or_boolean_pids_are_just_dead() {
        let tmp = tempfile::tempdir().unwrap();
        let sd = tmp.path().join("sessions");
        std::fs::create_dir(&sd).unwrap();
        std::fs::write(sd.join("1.json"), r#"{"pid": true}"#).unwrap();
        std::fs::write(sd.join("2.json"), r#"{"pid": 0.5}"#).unwrap();
        std::fs::write(sd.join("3.json"), r#"{"pid": -7}"#).unwrap();
        assert_eq!(scan_sessions_with(&alive(), tmp.path()), (vec![], 0));
    }

    #[test]
    fn status_and_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let sd = tmp.path().join("sessions");
        write_session(&sd, 1001, json!({"status": "busy"}));
        write_session(
            &sd,
            5000,
            json!({
                "sessionId": "sess-abc", "cwd": "/projects/foo",
                "startedAt": 1_700_000_000_000_i64, "kind": "bg",
                "entrypoint": "claude-desktop",
            }),
        );
        let (mut sessions, unreadable) = scan_sessions_with(&alive(), tmp.path());
        assert_eq!(unreadable, 0);
        sessions.sort_by_key(|s| s.pid);
        assert_eq!(sessions[0].status.as_deref(), Some("busy"));
        assert_eq!(
            sessions[1],
            ClaudeSession {
                pid: 5000,
                session_id: "sess-abc".into(),
                cwd: "/projects/foo".into(),
                started_at: 1_700_000_000_000,
                kind: "bg".into(),
                entrypoint: "claude-desktop".into(),
                status: None,
            }
        );
    }

    #[test]
    fn record_name_casing_follows_the_platform() {
        let tmp = tempfile::tempdir().unwrap();
        let sd = tmp.path().join("sessions");
        let rec = write_session(&sd, 1001, json!({}));
        std::fs::rename(&rec, sd.join("1001.JSON")).unwrap();
        let (sessions, unreadable) = scan_sessions_with(&alive(), tmp.path());
        assert_eq!(unreadable, 0);
        assert_eq!(sessions.len(), usize::from(cfg!(windows)));
    }

    #[test]
    fn real_scan_sees_this_process() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        let pid = i64::from(std::process::id());
        write_session(&tmp.path().join("sessions"), pid, json!({}));
        let (sessions, unreadable) = scan_sessions(&env, Some(tmp.path()));
        assert_eq!((pids(&sessions), unreadable), (vec![pid], 0));
        assert_eq!(list_sessions(&env, Some(tmp.path())).len(), 1);
    }

    #[cfg(unix)]
    fn non_root() -> bool {
        // SAFETY: plain getter.
        unsafe { libc::geteuid() != 0 }
    }

    #[cfg(unix)]
    #[test]
    fn an_unlistable_sessions_dir_counts_as_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        if !non_root() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let sd = tmp.path().join("sessions");
        write_session(&sd, i64::from(std::process::id()), json!({}));
        assert_ne!(scan_sessions_with(&alive(), tmp.path()), (vec![], 0));
        std::fs::set_permissions(&sd, std::fs::Permissions::from_mode(0o300)).unwrap();
        let result = scan_sessions_with(&alive(), tmp.path());
        std::fs::set_permissions(&sd, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.0.is_empty());
        assert!(result.1 > 0);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreachable_sessions_dir_counts_as_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        if !non_root() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        write_session(
            &profile.join("sessions"),
            i64::from(std::process::id()),
            json!({}),
        );
        std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o600)).unwrap();
        let result = scan_sessions_with(&alive(), &profile);
        std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.0.is_empty());
        assert!(result.1 > 0);
    }

    // --- IDE lockfiles ---

    fn write_ide_lock(dir: &Path, port: i64, overrides: Value) {
        let mut data = json!({
            "pid": port + 1000,
            "workspaceFolders": ["/home/user/project"],
            "ideName": "Visual Studio Code",
            "transport": "ws",
        });
        for (k, v) in overrides.as_object().unwrap() {
            data[k] = v.clone();
        }
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(format!("{port}.lock")), data.to_string()).unwrap();
    }

    #[test]
    fn reads_valid_lockfiles() {
        let tmp = tempfile::tempdir().unwrap();
        let ide = tmp.path().join("ide");
        write_ide_lock(&ide, 45000, json!({"ideName": "Visual Studio Code"}));
        write_ide_lock(
            &ide,
            45001,
            json!({"ideName": "Cursor", "workspaceFolders": ["/a", "/b"]}),
        );
        let mut found = list_ide_instances_with(&alive(), tmp.path());
        found.sort_by_key(|i| i.port);
        assert_eq!(
            found,
            [
                IdeInstance {
                    port: 45000,
                    pid: 46000,
                    ide_name: "Visual Studio Code".into(),
                    workspace_folders: vec!["/home/user/project".into()],
                },
                IdeInstance {
                    port: 45001,
                    pid: 46001,
                    ide_name: "Cursor".into(),
                    workspace_folders: vec!["/a".into(), "/b".into()],
                },
            ]
        );
    }

    #[test]
    fn ide_filters_dead_pids() {
        let tmp = tempfile::tempdir().unwrap();
        let ide = tmp.path().join("ide");
        write_ide_lock(&ide, 45000, json!({"pid": 2001}));
        write_ide_lock(&ide, 45001, json!({"pid": 2002}));
        let p = Fake {
            alive: Some(Box::new(|pid| pid == 2001)),
            ..Fake::default()
        };
        let found = list_ide_instances_with(&p, tmp.path());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].pid, 2001);
    }

    #[test]
    fn missing_ide_dir_and_bad_lockfiles_give_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(list_ide_instances_with(&alive(), tmp.path()), vec![]);
        let deep = "[".repeat(2000) + &"]".repeat(2000);
        for body in [
            "broken".to_string(),
            deep,
            "[]".into(),
            r#"{"ideName": "VS Code"}"#.into(),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let ide = tmp.path().join("ide");
            std::fs::create_dir(&ide).unwrap();
            std::fs::write(ide.join("9999.lock"), body).unwrap();
            assert_eq!(list_ide_instances_with(&alive(), tmp.path()), vec![]);
        }
    }

    #[test]
    fn running_instances_returns_both() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        assert_eq!(
            get_running_instances(&env, Some(tmp.path())),
            (vec![], vec![])
        );
        let pid = i64::from(std::process::id());
        write_session(&tmp.path().join("sessions"), pid, json!({}));
        write_ide_lock(&tmp.path().join("ide"), 45000, json!({"pid": pid}));
        let (sessions, ides) = get_running_instances(&env, Some(tmp.path()));
        assert_eq!((sessions.len(), ides.len()), (1, 1));
        assert_eq!(list_ide_instances(&env, Some(tmp.path())).len(), 1);
    }
}
