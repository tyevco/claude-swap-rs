//! `cswap service`: run the auto-switch engine (`cswap auto --json`) as a
//! per-user background service that starts at login.
//!
//! One service per user, registered with the platform's own service manager
//! and never with root or admin rights:
//!
//! | Platform | Manager | Definition |
//! |---|---|---|
//! | macOS | launchd | LaunchAgent `~/Library/LaunchAgents/io.github.tyevco.cswap.auto.plist`, loaded into `gui/<uid>` |
//! | Linux, WSL | systemd | user unit `~/.config/systemd/user/cswap-auto.service` (`systemctl --user`) |
//! | Windows | Task Scheduler | task `cswap-auto`, triggered at the user's logon |
//!
//! The service runs `<cswap> auto --json` with `CSWAP_SERVICE=1` set. Events go
//! to the log as JSON lines, so the tray can read the engine's decisions back
//! ([`crate::autoswitch::AutoSwitchEvent::from_json`]), and `cswap auto` writes
//! a stamp ([`STAMP_FILENAME`]: its pid, executable and version) while it runs
//! under the service. The log is `~/Library/Logs/cswap-auto.log` on macOS and
//! `cswap-auto.log` in the backup root elsewhere; it is rotated once to
//! `.log.1` past [`LOG_ROTATE_BYTES`] whenever the service is (re)started from
//! here.
//!
//! **Restart policy.** A crash is restarted, a clean exit is not: SIGTERM (a
//! `launchctl bootout`, `systemctl stop`) makes `cswap auto` finish its tick and
//! exit 0. launchd: `KeepAlive {SuccessfulExit: false}` with a 30 s
//! `ThrottleInterval`; systemd: `Restart=on-failure`, `RestartSec=30`; Task
//! Scheduler: `RestartOnFailure` every minute, three times.
//!
//! **The executable is pinned unresolved.** A definition outlives upgrades, and
//! a symlink keeps its path across them while its target does not: a Homebrew
//! `/opt/homebrew/bin/cswap` points into a versioned Cellar directory that the
//! next `brew upgrade` deletes. [`resolve_program`] therefore prefers a `cswap`
//! on `PATH` that is the running binary over the binary's own resolved path.
//! [`Service::status`] warns when the pinned executable is gone or is not the
//! running one, and `cswap upgrade` calls [`Service::after_upgrade`].
//!
//! **Environment.** A service manager does not inherit the installing shell's
//! environment. The Claude profile variables (`CLAUDE_CONFIG_DIR`,
//! `CLAUDE_SECURESTORAGE_CONFIG_DIR`, `XDG_DATA_HOME`) are forwarded so the
//! service manages the profile the installing shell manages, and the proxy and
//! CA variables so a user behind a proxy does not get a service that dials
//! direct. A forwarded key that is set but empty is forwarded empty: an empty
//! lowercase `https_proxy` cancels its uppercase twin. Because a proxy URL can
//! carry credentials, definitions are written owner-only and atomically. The
//! LaunchAgent also gets a `PATH` that finds a Homebrew or `~/.local/bin`
//! `claude`; launchd's default is `/usr/bin:/bin:/usr/sbin:/sbin`.
//!
//! **launchd.** A loaded job keeps its definition in memory, so a changed
//! plist only takes effect through `bootout` + `bootstrap` (a `kickstart`
//! would restart the old one). `bootout` can return before launchd has torn
//! the job down, and a `bootstrap` inside that window fails with "Operation
//! already in progress", so the job is polled until it is gone. `launchctl
//! print` nests dictionaries that repeat the job's keys (`state` among them);
//! the job's own fields are the lines at exactly one tab. Stopping boots the
//! job out and keeps the plist, so it starts again at the next login.
//!
//! **Windows.** `cswap.exe` is a console program, and a scheduled task that
//! runs one directly opens a console window at every logon. The task runs it
//! through `conhost.exe --headless` instead (Windows 10 1809 and later), which
//! gives the process a console that is never shown, and through `cmd /c` for
//! the environment and the redirect to the log, which Task Scheduler cannot do
//! itself. This needs no extra binary (a GUI-subsystem launcher would have to
//! be shipped and kept in step by `cswap upgrade`) and no script host
//! (VBScript is being removed from Windows). The task is registered from XML
//! (`schtasks /Create /XML`), which `/TR`'s 261-character limit rules out
//! otherwise, with no execution time limit (the default stops a task after
//! 72 hours). Task Scheduler reports no pid; running is the stamp's pid alive.
//!
//! Every service-manager call goes through a [`Runner`] with a timeout;
//! [`SystemRunner`] refuses to run anything under a sandboxed [`Env`], so
//! tests can never reach the real launchd, systemd or Task Scheduler.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::env::{Env, Platform};
use crate::fsutil::{self, WriteOptions};
use crate::json_output::SCHEMA_VERSION;
use crate::{Error, Result, paths, process_detection, settings, spawn};

/// The LaunchAgent's label.
pub const LABEL: &str = "io.github.tyevco.cswap.auto";
/// The systemd user unit.
pub const SYSTEMD_UNIT: &str = "cswap-auto.service";
/// The scheduled task's name.
pub const TASK_NAME: &str = "cswap-auto";
/// The service's log file name.
pub const LOG_FILENAME: &str = "cswap-auto.log";
/// Set to `1` in the service's environment; `cswap auto` writes its stamp
/// when it sees it.
pub const SERVICE_ENV: &str = "CSWAP_SERVICE";
/// The running service's stamp, in the backup root.
pub const STAMP_FILENAME: &str = "autoswitch_service.json";
/// What the service runs after the executable.
pub const SERVICE_ARGS: [&str; 2] = ["auto", "--json"];
/// The log is rotated once past this size when the service is (re)started.
pub const LOG_ROTATE_BYTES: u64 = 5 * 1024 * 1024;

/// Forwarded from the installing shell (see the module doc).
pub const PROFILE_ENV_KEYS: [&str; 3] = [
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_SECURESTORAGE_CONFIG_DIR",
    "XDG_DATA_HOME",
];
const PROXY_ENV_KEYS: [&str; 8] = [
    "https_proxy",
    "HTTPS_PROXY",
    "http_proxy",
    "HTTP_PROXY",
    "no_proxy",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];
const EXTRA_PATH_DIRS: [&str; 3] = ["~/.local/bin", "/opt/homebrew/bin", "/usr/local/bin"];
const BASE_PATH_DIRS: [&str; 4] = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"];

const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
const UNLOAD_TIMEOUT: Duration = Duration::from_secs(5);
const SPAWN_TIMEOUT: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(100);

/// The service manager of a platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Manager {
    Launchd,
    Systemd,
    TaskScheduler,
}

impl Manager {
    pub fn for_platform(platform: Platform) -> Option<Manager> {
        match platform {
            Platform::MacOs => Some(Manager::Launchd),
            Platform::Linux | Platform::Wsl => Some(Manager::Systemd),
            Platform::Windows => Some(Manager::TaskScheduler),
            Platform::Unknown => None,
        }
    }

    /// The name in `--json` output.
    pub fn as_str(self) -> &'static str {
        match self {
            Manager::Launchd => "launchd",
            Manager::Systemd => "systemd",
            Manager::TaskScheduler => "task-scheduler",
        }
    }

    /// The service's name within the manager.
    pub fn service_name(self) -> &'static str {
        match self {
            Manager::Launchd => LABEL,
            Manager::Systemd => SYSTEMD_UNIT,
            Manager::TaskScheduler => TASK_NAME,
        }
    }
}

/// What a service-manager command printed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CmdOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CmdOutput {
    pub fn ok(&self) -> bool {
        self.code == 0
    }

    fn detail(&self) -> String {
        let text = if self.stderr.trim().is_empty() {
            self.stdout.trim()
        } else {
            self.stderr.trim()
        };
        text.to_string()
    }
}

/// Runs one service-manager command: `launchctl`, `systemctl` or `schtasks`.
/// An `Err` is a command that could not be run at all.
pub trait Runner: Send + Sync {
    fn run(&self, program: &str, args: &[&str]) -> std::result::Result<CmdOutput, String>;
}

/// The real runner: the program with the [`Env`]'s variables and a timeout.
/// Refuses everything under a sandboxed `Env`.
pub struct SystemRunner {
    env: Env,
}

impl SystemRunner {
    pub fn new(env: &Env) -> Self {
        SystemRunner { env: env.clone() }
    }
}

impl Runner for SystemRunner {
    fn run(&self, program: &str, args: &[&str]) -> std::result::Result<CmdOutput, String> {
        if self.env.is_sandboxed() {
            return Err(format!(
                "{program} is never run from a sandboxed environment"
            ));
        }
        let mut cmd = std::process::Command::new(program);
        cmd.args(args).env_clear().envs(self.env.vars());
        #[cfg(windows)]
        {
            // The tray polls the service from a GUI process; without this
            // every schtasks call would flash a console window.
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let out = spawn::run(&mut cmd, None, COMMAND_TIMEOUT).map_err(|e| match e {
            spawn::RunError::Io(e) if e.kind() == std::io::ErrorKind::NotFound => {
                format!("{program} not found")
            }
            e => format!("{program}: {e}"),
        })?;
        Ok(CmdOutput {
            code: out.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// The service's state, for `cswap service status` and the tray.
#[derive(Debug, Clone, PartialEq)]
pub struct ServiceStatus {
    pub manager: Manager,
    pub installed: bool,
    pub running: bool,
    /// The manager's own word for the state (`running`, `active`, ...), when it has one.
    pub state: Option<String>,
    pub pid: Option<u32>,
    /// The executable the definition runs.
    pub exe: Option<PathBuf>,
    pub exe_exists: bool,
    /// This cswap, as [`resolve_program`] pins it.
    pub current_exe: Option<PathBuf>,
    /// The definition file (none for a scheduled task, which lives in Task Scheduler).
    pub definition: Option<PathBuf>,
    pub log: PathBuf,
    /// The running service's version, from its stamp.
    pub version: Option<String>,
    pub warnings: Vec<String>,
}

impl ServiceStatus {
    /// The `--json` payload (`cswap service status --json`).
    pub fn to_json(&self) -> Value {
        let path = |p: &Option<PathBuf>| {
            p.as_ref()
                .map_or(Value::Null, |p| json!(p.to_string_lossy()))
        };
        json!({
            "schemaVersion": SCHEMA_VERSION,
            "manager": self.manager.as_str(),
            "name": self.manager.service_name(),
            "installed": self.installed,
            "running": self.running,
            "state": self.state,
            "pid": self.pid,
            "exe": path(&self.exe),
            "exeExists": self.exe_exists,
            "currentExe": path(&self.current_exe),
            "definition": path(&self.definition),
            "log": self.log.to_string_lossy(),
            "version": self.version,
            "warnings": self.warnings,
        })
    }
}

/// The stamp `cswap auto` writes while it runs under the service.
#[derive(Debug, Clone, PartialEq)]
pub struct Stamp {
    pub pid: u32,
    pub exe: Option<String>,
    pub version: Option<String>,
    pub started_at: Option<f64>,
}

pub fn stamp_path(backup_dir: &Path) -> PathBuf {
    backup_dir.join(STAMP_FILENAME)
}

/// Whether this process runs under the service (`CSWAP_SERVICE` set).
pub fn running_under_service(env: &Env) -> bool {
    env.var_nonempty(SERVICE_ENV).is_some()
}

/// Record the running service process.
pub fn write_stamp(
    env: &Env,
    backup_dir: &Path,
    pid: u32,
    exe: Option<&Path>,
    version: &str,
) -> Result<()> {
    let mut data = Map::new();
    data.insert("pid".into(), json!(pid));
    data.insert(
        "exe".into(),
        exe.map_or(Value::Null, |p| json!(p.to_string_lossy())),
    );
    data.insert("version".into(), json!(version));
    data.insert("startedAt".into(), json!(now_secs(env)));
    settings::atomic_write_json(env, &stamp_path(backup_dir), &data)
}

pub fn read_stamp(backup_dir: &Path) -> Option<Stamp> {
    let text = std::fs::read_to_string(stamp_path(backup_dir)).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    Some(Stamp {
        pid: u32::try_from(v.get("pid")?.as_u64()?).ok()?,
        exe: v.get("exe").and_then(Value::as_str).map(str::to_owned),
        version: v.get("version").and_then(Value::as_str).map(str::to_owned),
        started_at: v.get("startedAt").and_then(Value::as_f64),
    })
}

/// Remove the stamp; with `pid`, only when it is that process's.
pub fn clear_stamp(env: &Env, backup_dir: &Path, pid: Option<u32>) {
    let path = stamp_path(backup_dir);
    if let Some(pid) = pid
        && read_stamp(backup_dir).is_some_and(|s| s.pid != pid)
    {
        return;
    }
    if path.exists() && env.check_write(&path).is_ok() {
        let _ = std::fs::remove_file(&path);
    }
}

fn now_secs(env: &Env) -> f64 {
    env.clock
        .now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// The executable a definition should pin for the running binary `current`:
/// a `cswap` (or `claude-swap`) on the `Env`'s `PATH` that is this binary,
/// unresolved, so a symlink that survives upgrades is pinned rather than the
/// versioned file it points at; otherwise `current` itself.
pub fn resolve_program(env: &Env, current: &Path) -> PathBuf {
    let Some(name) = current.file_name() else {
        return current.to_path_buf();
    };
    let Ok(real) = std::fs::canonicalize(current) else {
        return current.to_path_buf();
    };
    if let Some(path_var) = env.var_nonempty("PATH") {
        for dir in std::env::split_paths(path_var) {
            let candidate = dir.join(name);
            if candidate.is_absolute() && std::fs::canonicalize(&candidate).is_ok_and(|c| c == real)
            {
                return candidate;
            }
        }
    }
    current.to_path_buf()
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// The variables written into the definition: `CSWAP_SERVICE=1`, then each
/// forwarded key the `Env` has, empty values included.
pub fn service_environment(env: &Env) -> Vec<(String, String)> {
    let mut out = vec![(SERVICE_ENV.to_string(), "1".to_string())];
    for key in PROXY_ENV_KEYS.iter().chain(PROFILE_ENV_KEYS.iter()) {
        if let Some(v) = env.var(key) {
            out.push(((*key).to_string(), v.to_string_lossy().into_owned()));
        }
    }
    out
}

fn launchd_path(env: &Env, program: &Path) -> String {
    let mut dirs: Vec<String> = Vec::new();
    if let Some(parent) = program.parent().filter(|p| !p.as_os_str().is_empty()) {
        dirs.push(parent.to_string_lossy().into_owned());
    }
    for d in EXTRA_PATH_DIRS.iter().chain(BASE_PATH_DIRS.iter()) {
        let expanded = match d.strip_prefix("~/") {
            Some(rest) => env.home.join(rest).to_string_lossy().into_owned(),
            None => (*d).to_string(),
        };
        if !dirs.contains(&expanded) {
            dirs.push(expanded);
        }
    }
    dirs.join(":")
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// The LaunchAgent plist.
pub fn launchd_plist(env: &Env, program: &Path, log: &Path) -> String {
    let s = |v: &str| format!("<string>{}</string>", xml_escape(v));
    let mut args = vec![s(&program.to_string_lossy())];
    args.extend(SERVICE_ARGS.iter().map(|a| s(a)));
    let mut vars = vec![format!(
        "\t\t<key>PATH</key>\n\t\t{}",
        s(&launchd_path(env, program))
    )];
    for (k, v) in service_environment(env) {
        vars.push(format!("\t\t<key>{}</key>\n\t\t{}", xml_escape(&k), s(&v)));
    }
    let log = xml_escape(&log.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		{args}
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>ThrottleInterval</key>
	<integer>30</integer>
	<key>ProcessType</key>
	<string>Background</string>
	<key>EnvironmentVariables</key>
	<dict>
{vars}
	</dict>
	<key>StandardOutPath</key>
	<string>{log}</string>
	<key>StandardErrorPath</key>
	<string>{log}</string>
</dict>
</plist>
"#,
        args = args.join("\n\t\t"),
        vars = vars.join("\n"),
    )
}

/// The executable a plist runs: the first string of `ProgramArguments`.
pub fn plist_program(text: &str) -> Option<PathBuf> {
    let after = &text[text.find("<key>ProgramArguments</key>")?..];
    let start = after.find("<string>")? + "<string>".len();
    let end = start + after[start..].find("</string>")?;
    Some(PathBuf::from(xml_unescape(&after[start..end])))
}

/// A word for a systemd unit: quoted, with `\`, `"`, `%` and `$` escaped.
fn systemd_quote(s: &str) -> String {
    let escaped = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('$', "$$");
    format!("\"{escaped}\"")
}

/// The systemd user unit.
pub fn systemd_unit(env: &Env, program: &Path, log: &Path) -> String {
    let mut exec = vec![systemd_quote(&program.to_string_lossy())];
    exec.extend(SERVICE_ARGS.iter().map(|a| (*a).to_string()));
    let vars: String = service_environment(env)
        .iter()
        .map(|(k, v)| format!("Environment={}\n", systemd_quote(&format!("{k}={v}"))))
        .collect();
    // `append:` takes the rest of the line as the path; only specifiers expand.
    let log = log.to_string_lossy().replace('%', "%%");
    format!(
        "[Unit]\n\
         Description=cswap auto-switch for Claude Code accounts\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec}\n\
         {vars}\
         Restart=on-failure\n\
         RestartSec=30\n\
         StandardOutput=append:{log}\n\
         StandardError=append:{log}\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        exec = exec.join(" "),
    )
}

/// The executable a unit runs: the first word of `ExecStart`.
pub fn unit_program(text: &str) -> Option<PathBuf> {
    let line = text.lines().find_map(|l| l.strip_prefix("ExecStart="))?;
    let word = if let Some(rest) = line.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => out.push(chars.next()?),
                '"' => break,
                _ => out.push(c),
            }
        }
        out.replace("%%", "%").replace("$$", "$")
    } else {
        line.split_whitespace().next()?.to_string()
    };
    Some(PathBuf::from(word))
}

/// The scheduled task's arguments to `conhost.exe`: `--headless`, then a
/// `cmd /c` line that sets the environment, runs cswap and appends its
/// output to the log. Empty values are skipped (`set "K="` would unset).
pub fn task_arguments(env: &Env, program: &Path, log: &Path) -> String {
    let mut line: Vec<String> = service_environment(env)
        .into_iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| format!("set \"{k}={v}\""))
        .collect();
    line.push(format!(
        "\"{}\" {} >> \"{}\" 2>&1",
        program.to_string_lossy(),
        SERVICE_ARGS.join(" "),
        log.to_string_lossy()
    ));
    format!("--headless cmd.exe /d /s /c \"{}\"", line.join(" & "))
}

/// The executable a task runs, read back from [`task_arguments`].
pub fn task_program(arguments: &str) -> Option<PathBuf> {
    let marker = format!("\" {}", SERVICE_ARGS.join(" "));
    let end = arguments.find(&marker)?;
    let start = arguments[..end].rfind('"')? + 1;
    Some(PathBuf::from(&arguments[start..end]))
}

/// The scheduled task's XML definition.
pub fn task_xml(env: &Env, program: &Path, log: &Path) -> String {
    let user = match (env.var_nonempty("USERDOMAIN"), env.var_nonempty("USERNAME")) {
        (Some(d), Some(u)) => Some(format!("{}\\{}", d.to_string_lossy(), u.to_string_lossy())),
        (None, Some(u)) => Some(u.to_string_lossy().into_owned()),
        _ => None,
    };
    let user_id = user
        .map(|u| format!("<UserId>{}</UserId>", xml_escape(&u)))
        .unwrap_or_default();
    let args = xml_escape(&task_arguments(env, program, log));
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>cswap auto-switch for Claude Code accounts</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      {user_id}
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      {user_id}
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>3</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>%SystemRoot%\System32\conhost.exe</Command>
      <Arguments>{args}</Arguments>
    </Exec>
  </Actions>
</Task>
"#
    )
}

/// `Arguments` of a task's XML as `schtasks /Query /XML` prints it.
fn task_xml_arguments(xml: &str) -> Option<String> {
    let start = xml.find("<Arguments>")? + "<Arguments>".len();
    let end = start + xml[start..].find("</Arguments>")?;
    Some(xml_unescape(&xml[start..end]))
}

/// `(state, pid)` of the job in `launchctl print` output: the job's own
/// fields only, the lines at exactly one tab.
pub fn launchctl_job(text: &str) -> (Option<String>, Option<u32>) {
    let (mut state, mut pid) = (None, None);
    for line in text.lines() {
        if !line.starts_with('\t') || line.starts_with("\t\t") {
            continue;
        }
        let t = line.trim();
        if state.is_none()
            && let Some(v) = t.strip_prefix("state = ")
        {
            state = Some(v.trim().to_string());
        } else if pid.is_none()
            && let Some(v) = t.strip_prefix("pid = ")
        {
            pid = v.trim().parse().ok();
        }
    }
    (state, pid)
}

/// `Key=Value` lines of `systemctl show`.
pub fn systemctl_show(text: &str) -> Map<String, Value> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), json!(v)))
        .collect()
}

/// Encode XML text for `schtasks /XML`, which wants UTF-16 with a BOM.
fn utf16le_with_bom(text: &str) -> Vec<u8> {
    let mut out = vec![0xFF, 0xFE];
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

/// The per-user background service on this platform.
pub struct Service<'a> {
    env: &'a Env,
    runner: &'a dyn Runner,
    pub manager: Manager,
    uid: u32,
    backup_dir: PathBuf,
}

fn current_uid() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: getuid has no preconditions and cannot fail.
        unsafe { libc::getuid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

impl<'a> Service<'a> {
    /// The service for the `Env`'s platform; an error where there is no
    /// supported service manager.
    pub fn new(env: &'a Env, runner: &'a dyn Runner) -> Result<Self> {
        let manager = Manager::for_platform(env.platform).ok_or_else(|| {
            Error::Service("No supported service manager on this platform.".into())
        })?;
        Ok(Service {
            env,
            runner,
            manager,
            uid: current_uid(),
            backup_dir: paths::backup_root(env),
        })
    }

    /// The launchd domain's uid (tests).
    pub fn with_uid(mut self, uid: u32) -> Self {
        self.uid = uid;
        self
    }

    /// The definition file; `None` for a scheduled task.
    pub fn definition_path(&self) -> Option<PathBuf> {
        match self.manager {
            Manager::Launchd => Some(
                self.env
                    .home
                    .join("Library")
                    .join("LaunchAgents")
                    .join(format!("{LABEL}.plist")),
            ),
            Manager::Systemd => {
                let config = self
                    .env
                    .var_nonempty("XDG_CONFIG_HOME")
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .unwrap_or_else(|| self.env.home.join(".config"));
                Some(config.join("systemd").join("user").join(SYSTEMD_UNIT))
            }
            Manager::TaskScheduler => None,
        }
    }

    pub fn log_path(&self) -> PathBuf {
        match self.manager {
            Manager::Launchd => self
                .env
                .home
                .join("Library")
                .join("Logs")
                .join(LOG_FILENAME),
            _ => self.backup_dir.join(LOG_FILENAME),
        }
    }

    fn run(&self, program: &str, args: &[&str]) -> Result<CmdOutput> {
        self.runner.run(program, args).map_err(Error::Service)
    }

    fn require(&self, program: &str, args: &[&str]) -> Result<CmdOutput> {
        let out = self.run(program, args)?;
        if out.ok() {
            return Ok(out);
        }
        let detail = out.detail();
        Err(Error::Service(format!(
            "{program} {} failed (exit {}){}",
            args.first().copied().unwrap_or_default(),
            out.code,
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        )))
    }

    fn launchctl(&self, args: &[&str]) -> Result<CmdOutput> {
        self.run("/bin/launchctl", args)
    }

    fn systemctl(&self, args: &[&str]) -> Result<CmdOutput> {
        let mut all = vec!["--user"];
        all.extend_from_slice(args);
        self.run("systemctl", &all)
    }

    fn schtasks(&self, args: &[&str]) -> Result<CmdOutput> {
        self.run("schtasks.exe", args)
    }

    fn launchd_target(&self) -> String {
        format!("gui/{}/{LABEL}", self.uid)
    }

    fn launchd_domain(&self) -> String {
        format!("gui/{}", self.uid)
    }

    fn launchd_job(&self) -> Option<(Option<String>, Option<u32>)> {
        let out = self.launchctl(&["print", &self.launchd_target()]).ok()?;
        out.ok().then(|| launchctl_job(&out.stdout))
    }

    fn wait_until(&self, timeout: Duration, done: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if done() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(POLL);
        }
    }

    fn launchd_bootout(&self) -> Result<()> {
        if self.launchd_job().is_none() {
            return Ok(());
        }
        self.launchctl(&["bootout", &self.launchd_target()])?;
        if !self.wait_until(UNLOAD_TIMEOUT, || self.launchd_job().is_none()) {
            return Err(Error::Service(
                "launchd did not unload the service in time; try again in a moment".into(),
            ));
        }
        Ok(())
    }

    fn launchd_bootstrap(&self, plist: &Path) -> Result<()> {
        // Clears a `launchctl disable` left by an earlier setup, which would
        // make the bootstrap fail.
        let _ = self.launchctl(&["enable", &self.launchd_target()]);
        let plist = plist.to_string_lossy();
        self.require(
            "/bin/launchctl",
            &["bootstrap", &self.launchd_domain(), &plist],
        )
        .map(drop)
    }

    fn systemd_state(&self) -> Option<Map<String, Value>> {
        let out = self
            .systemctl(&[
                "show",
                SYSTEMD_UNIT,
                "--property=ActiveState,SubState,MainPID,LoadState",
            ])
            .ok()?;
        out.ok().then(|| systemctl_show(&out.stdout))
    }

    fn task_query(&self) -> Option<String> {
        let out = self.schtasks(&["/Query", "/TN", TASK_NAME, "/XML"]).ok()?;
        out.ok().then_some(out.stdout)
    }

    /// The stamp's pid, when its process is alive.
    fn stamp_pid(&self) -> Option<u32> {
        let stamp = read_stamp(&self.backup_dir)?;
        process_detection::is_pid_alive(i64::from(stamp.pid)).then_some(stamp.pid)
    }

    pub fn is_installed(&self) -> bool {
        match self.definition_path() {
            Some(p) => p.is_file(),
            None => self.task_query().is_some(),
        }
    }

    fn write_definition(&self, path: &Path, data: &[u8]) -> Result<()> {
        let parent = path.parent().unwrap_or(Path::new("."));
        self.env.check_write(parent)?;
        std::fs::create_dir_all(parent)?;
        fsutil::atomic_write_bytes(self.env, path, data, WriteOptions::default())
    }

    fn prepare_log(&self) -> Result<()> {
        let log = self.log_path();
        let parent = log.parent().unwrap_or(Path::new("."));
        self.env.check_write(parent)?;
        std::fs::create_dir_all(parent)?;
        rotate_log(self.env, &log)
    }

    /// Write the definition for `program` and (re)start the service: a running
    /// one is replaced, so an install after an upgrade or a profile change
    /// takes effect at once.
    pub fn install(&self, program: &Path) -> Result<ServiceStatus> {
        self.prepare_log()?;
        let log = self.log_path();
        match self.manager {
            Manager::Launchd => {
                let plist = self.definition_path().expect("launchd has a plist");
                self.write_definition(&plist, launchd_plist(self.env, program, &log).as_bytes())?;
                self.launchd_bootout()?;
                self.launchd_bootstrap(&plist)?;
            }
            Manager::Systemd => {
                let unit = self.definition_path().expect("systemd has a unit file");
                self.write_definition(&unit, systemd_unit(self.env, program, &log).as_bytes())?;
                let unavailable = |e: Error| {
                    Error::Service(format!(
                        "{e}. The unit was written to {}; enable it with \
                         `systemctl --user enable --now {SYSTEMD_UNIT}` once a user \
                         systemd is running.",
                        unit.display()
                    ))
                };
                self.require("systemctl", &["--user", "daemon-reload"])
                    .map_err(unavailable)?;
                self.require("systemctl", &["--user", "enable", SYSTEMD_UNIT])
                    .map_err(unavailable)?;
                self.require("systemctl", &["--user", "restart", SYSTEMD_UNIT])?;
            }
            Manager::TaskScheduler => {
                let xml_path = self.backup_dir.join(format!("{TASK_NAME}-task.xml"));
                self.write_definition(
                    &xml_path,
                    &utf16le_with_bom(&task_xml(self.env, program, &log)),
                )?;
                let xml_arg = xml_path.to_string_lossy().into_owned();
                let created = self.require(
                    "schtasks.exe",
                    &["/Create", "/TN", TASK_NAME, "/XML", &xml_arg, "/F"],
                );
                if self.env.check_write(&xml_path).is_ok() {
                    let _ = std::fs::remove_file(&xml_path);
                }
                created?;
                if self.stamp_pid().is_some() {
                    let _ = self.schtasks(&["/End", "/TN", TASK_NAME]);
                    clear_stamp(self.env, &self.backup_dir, None);
                }
                self.require("schtasks.exe", &["/Run", "/TN", TASK_NAME])?;
            }
        }
        self.wait_for_pid();
        Ok(self.status(Some(program)))
    }

    fn wait_for_pid(&self) {
        if self.manager != Manager::TaskScheduler {
            self.wait_until(SPAWN_TIMEOUT, || self.status(None).pid.is_some());
        }
    }

    fn require_installed(&self) -> Result<()> {
        if self.is_installed() {
            Ok(())
        } else {
            Err(Error::Service(
                "The background service is not installed. Run `cswap service install`.".into(),
            ))
        }
    }

    /// Start the installed service; a running one is left alone.
    pub fn start(&self) -> Result<()> {
        self.require_installed()?;
        self.prepare_log()?;
        match self.manager {
            Manager::Launchd => match self.launchd_job() {
                Some((_, Some(_))) => {}
                Some((_, None)) => {
                    self.require("/bin/launchctl", &["kickstart", &self.launchd_target()])?;
                }
                None => {
                    let plist = self.definition_path().expect("launchd has a plist");
                    self.launchd_bootstrap(&plist)?;
                }
            },
            Manager::Systemd => {
                self.require("systemctl", &["--user", "start", SYSTEMD_UNIT])?;
            }
            Manager::TaskScheduler => {
                if self.stamp_pid().is_none() {
                    self.require("schtasks.exe", &["/Run", "/TN", TASK_NAME])?;
                }
            }
        }
        self.wait_for_pid();
        Ok(())
    }

    /// Stop the service for this session; it starts again at the next login.
    pub fn stop(&self) -> Result<()> {
        self.require_installed()?;
        match self.manager {
            Manager::Launchd => self.launchd_bootout()?,
            Manager::Systemd => {
                self.require("systemctl", &["--user", "stop", SYSTEMD_UNIT])?;
            }
            Manager::TaskScheduler => {
                if self.stamp_pid().is_some() {
                    self.require("schtasks.exe", &["/End", "/TN", TASK_NAME])?;
                }
                clear_stamp(self.env, &self.backup_dir, None);
            }
        }
        Ok(())
    }

    /// Restart the service (start it when stopped).
    pub fn restart(&self) -> Result<()> {
        self.require_installed()?;
        self.prepare_log()?;
        match self.manager {
            Manager::Launchd => {
                if self.launchd_job().is_some() {
                    self.require(
                        "/bin/launchctl",
                        &["kickstart", "-k", &self.launchd_target()],
                    )?;
                } else {
                    let plist = self.definition_path().expect("launchd has a plist");
                    self.launchd_bootstrap(&plist)?;
                }
            }
            Manager::Systemd => {
                self.require("systemctl", &["--user", "restart", SYSTEMD_UNIT])?;
            }
            Manager::TaskScheduler => {
                if self.stamp_pid().is_some() {
                    let _ = self.schtasks(&["/End", "/TN", TASK_NAME]);
                    clear_stamp(self.env, &self.backup_dir, None);
                }
                self.require("schtasks.exe", &["/Run", "/TN", TASK_NAME])?;
            }
        }
        self.wait_for_pid();
        Ok(())
    }

    /// Stop the service and remove its definition. `false` when it was not
    /// installed.
    pub fn uninstall(&self) -> Result<bool> {
        let installed = self.is_installed();
        match self.manager {
            Manager::Launchd => {
                self.launchd_bootout()?;
                if let Some(plist) = self.definition_path().filter(|p| p.exists()) {
                    self.env.check_write(&plist)?;
                    std::fs::remove_file(&plist)?;
                }
            }
            Manager::Systemd => {
                if installed {
                    let _ = self.systemctl(&["disable", "--now", SYSTEMD_UNIT]);
                }
                if let Some(unit) = self.definition_path().filter(|p| p.exists()) {
                    self.env.check_write(&unit)?;
                    std::fs::remove_file(&unit)?;
                    let _ = self.systemctl(&["daemon-reload"]);
                }
            }
            Manager::TaskScheduler => {
                if installed {
                    let _ = self.schtasks(&["/End", "/TN", TASK_NAME]);
                    self.require("schtasks.exe", &["/Delete", "/TN", TASK_NAME, "/F"])?;
                }
            }
        }
        clear_stamp(self.env, &self.backup_dir, None);
        Ok(installed)
    }

    /// The service's state. `current` is this cswap's executable, compared
    /// with the one the definition runs.
    pub fn status(&self, current: Option<&Path>) -> ServiceStatus {
        let definition = self.definition_path();
        let (installed, exe, running, state, pid) = match self.manager {
            Manager::Launchd => {
                let plist = definition.clone().expect("launchd has a plist");
                let text = std::fs::read_to_string(&plist).ok();
                let job = self.launchd_job();
                let state = job
                    .as_ref()
                    .map(|(s, _)| s.clone().unwrap_or_else(|| "loaded".into()));
                let pid = job.as_ref().and_then(|(_, p)| *p);
                (
                    text.is_some(),
                    text.as_deref().and_then(plist_program),
                    pid.is_some(),
                    state,
                    pid,
                )
            }
            Manager::Systemd => {
                let unit = definition.clone().expect("systemd has a unit file");
                let text = std::fs::read_to_string(&unit).ok();
                let show = text.as_ref().and_then(|_| self.systemd_state());
                let field = |k: &str| {
                    show.as_ref()
                        .and_then(|m| m.get(k))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                };
                let active = field("ActiveState");
                let pid = field("MainPID")
                    .and_then(|p| p.parse::<u32>().ok())
                    .filter(|p| *p > 0);
                (
                    text.is_some(),
                    text.as_deref().and_then(unit_program),
                    active.as_deref() == Some("active"),
                    active,
                    pid,
                )
            }
            Manager::TaskScheduler => {
                let xml = self.task_query();
                let pid = xml.as_ref().and_then(|_| self.stamp_pid());
                (
                    xml.is_some(),
                    xml.as_deref()
                        .and_then(task_xml_arguments)
                        .and_then(|a| task_program(&a)),
                    pid.is_some(),
                    xml.as_ref()
                        .map(|_| if pid.is_some() { "running" } else { "ready" }.to_string()),
                    pid,
                )
            }
        };
        let current_exe = current.map(|c| resolve_program(self.env, c));
        let exe_exists = exe.as_ref().is_some_and(|e| e.is_file());
        let mut warnings = Vec::new();
        if let Some(exe) = exe.as_ref().filter(|_| installed) {
            if !exe_exists {
                warnings.push(format!(
                    "The service runs {}, which no longer exists. Run `cswap service install` \
                     to point it at this cswap.",
                    exe.display()
                ));
            } else if let Some(cur) = current_exe.as_ref().filter(|c| !same_file(exe, c)) {
                warnings.push(format!(
                    "The service runs {}, not this cswap ({}). Run `cswap service install` to \
                     switch it.",
                    exe.display(),
                    cur.display()
                ));
            }
        }
        let version = read_stamp(&self.backup_dir)
            .filter(|s| pid == Some(s.pid))
            .and_then(|s| s.version);
        ServiceStatus {
            manager: self.manager,
            installed,
            running,
            state,
            pid,
            exe,
            exe_exists,
            current_exe,
            definition,
            log: self.log_path(),
            version,
            warnings,
        }
    }

    /// After `cswap upgrade` replaced the binary: an installed service whose
    /// executable is gone or is not `program` is re-pointed (reinstalled), and
    /// a running one is restarted onto the new build. The message to print,
    /// or `None` when no service is installed.
    pub fn after_upgrade(&self, program: &Path) -> Result<Option<String>> {
        let status = self.status(Some(program));
        if !status.installed {
            return Ok(None);
        }
        let pinned = resolve_program(self.env, program);
        let stale = status
            .exe
            .as_ref()
            .is_none_or(|e| !status.exe_exists || !same_file(e, &pinned));
        if stale {
            self.install(&pinned)?;
            return Ok(Some(format!(
                "Background service re-pointed at {} and restarted.",
                pinned.display()
            )));
        }
        if status.running {
            self.restart()?;
            return Ok(Some(
                "Background service restarted onto the new build.".into(),
            ));
        }
        Ok(Some(
            "Background service is installed but stopped; it runs the new build at its next start."
                .into(),
        ))
    }
}

/// Move `log` to `<log>.1` once it is past [`LOG_ROTATE_BYTES`].
pub fn rotate_log(env: &Env, log: &Path) -> Result<()> {
    let Ok(meta) = std::fs::metadata(log) else {
        return Ok(());
    };
    if meta.len() <= LOG_ROTATE_BYTES {
        return Ok(());
    }
    let mut old = log.as_os_str().to_owned();
    old.push(".1");
    let old = PathBuf::from(old);
    env.check_write(log)?;
    env.check_write(&old)?;
    fsutil::replace_with_retry(log, &old)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::Mutex;

    /// Records every call and answers from a script; unscripted calls succeed
    /// with no output.
    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<String>>,
        answers: Mutex<BTreeMap<String, VecDeque<CmdOutput>>>,
        sticky: Mutex<BTreeMap<String, CmdOutput>>,
    }

    impl Fake {
        /// Answer calls starting with `prefix` with `out`, once.
        fn once(&self, prefix: &str, code: i32, stdout: &str) {
            self.answers
                .lock()
                .unwrap()
                .entry(prefix.into())
                .or_default()
                .push_back(CmdOutput {
                    code,
                    stdout: stdout.into(),
                    stderr: String::new(),
                });
        }
        /// Answer calls starting with `prefix` with `out` from now on.
        fn always(&self, prefix: &str, code: i32, stdout: &str) {
            self.sticky.lock().unwrap().insert(
                prefix.into(),
                CmdOutput {
                    code,
                    stdout: stdout.into(),
                    stderr: String::new(),
                },
            );
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Runner for Fake {
        fn run(&self, program: &str, args: &[&str]) -> std::result::Result<CmdOutput, String> {
            let line = format!("{program} {}", args.join(" "));
            self.calls.lock().unwrap().push(line.clone());
            let mut answers = self.answers.lock().unwrap();
            for (prefix, queue) in answers.iter_mut() {
                if line.starts_with(prefix.as_str())
                    && let Some(out) = queue.pop_front()
                {
                    return Ok(out);
                }
            }
            for (prefix, out) in self.sticky.lock().unwrap().iter() {
                if line.starts_with(prefix.as_str()) {
                    return Ok(out.clone());
                }
            }
            Ok(CmdOutput::default())
        }
    }

    const PRINT: &str = "/bin/launchctl print gui/501/io.github.tyevco.cswap.auto";
    const LOADED: &str = "gui/501/io.github.tyevco.cswap.auto = {\n\tactive count = 1\n\tstate = running\n\tpid = 4242\n\tendpoints = {\n\t\tstate = active\n\t\tpid = 1\n\t}\n}\n";

    fn env(tmp: &tempfile::TempDir, platform: Platform) -> Env {
        Env::sandbox(tmp.path(), platform)
    }

    fn exe(env: &Env) -> PathBuf {
        let bin = env.home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("cswap");
        std::fs::write(&exe, b"bin").unwrap();
        exe
    }

    #[test]
    fn the_system_runner_refuses_a_sandbox() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env(&tmp, Platform::MacOs);
        let err = SystemRunner::new(&env)
            .run("/bin/launchctl", &["list"])
            .unwrap_err();
        assert!(err.contains("sandboxed"), "{err}");
    }

    #[test]
    fn plist_runs_auto_json_with_the_forwarded_environment() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env(&tmp, Platform::MacOs)
            .with_var("CLAUDE_CONFIG_DIR", "/p/a&b")
            .with_var("https_proxy", "")
            .with_var("UNRELATED", "x");
        let program = PathBuf::from("/opt/homebrew/bin/cswap");
        let text = launchd_plist(&env, &program, Path::new("/L/cswap-auto.log"));
        assert!(text.contains("<string>/opt/homebrew/bin/cswap</string>\n\t\t<string>auto</string>\n\t\t<string>--json</string>"));
        assert!(text.contains("<key>CSWAP_SERVICE</key>\n\t\t<string>1</string>"));
        assert!(text.contains("<key>CLAUDE_CONFIG_DIR</key>\n\t\t<string>/p/a&amp;b</string>"));
        assert!(text.contains("<key>https_proxy</key>\n\t\t<string></string>"));
        assert!(!text.contains("UNRELATED"));
        assert!(text.contains("<key>SuccessfulExit</key>\n\t\t<false/>"));
        assert!(text.contains("<string>/opt/homebrew/bin:"));
        assert_eq!(plist_program(&text), Some(program));
    }

    #[test]
    fn unit_quotes_and_reads_back_its_program() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env(&tmp, Platform::Linux).with_var("XDG_DATA_HOME", "/d/100%");
        let program = PathBuf::from("/home/u/my bin/cswap$x");
        let text = systemd_unit(&env, &program, Path::new("/s/cswap-auto.log"));
        assert!(text.contains("ExecStart=\"/home/u/my bin/cswap$$x\" auto --json\n"));
        assert!(text.contains("Environment=\"CSWAP_SERVICE=1\"\n"));
        assert!(text.contains("Environment=\"XDG_DATA_HOME=/d/100%%\"\n"));
        assert!(text.contains("Restart=on-failure\n"));
        assert!(text.contains("StandardOutput=append:/s/cswap-auto.log\n"));
        assert_eq!(unit_program(&text), Some(program));
    }

    #[test]
    fn task_runs_headless_and_reads_back_its_program() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env(&tmp, Platform::Windows)
            .with_var("USERDOMAIN", "PC")
            .with_var("USERNAME", "ty")
            .with_var("CLAUDE_CONFIG_DIR", "C:\\p");
        let program = PathBuf::from("C:\\Users\\ty\\bin\\cswap.exe");
        let log = Path::new("C:\\Users\\ty\\.claude-swap-backup\\cswap-auto.log");
        let args = task_arguments(&env, &program, log);
        assert_eq!(
            args,
            "--headless cmd.exe /d /s /c \"set \"CSWAP_SERVICE=1\" & set \"CLAUDE_CONFIG_DIR=C:\\p\" & \
             \"C:\\Users\\ty\\bin\\cswap.exe\" auto --json >> \
             \"C:\\Users\\ty\\.claude-swap-backup\\cswap-auto.log\" 2>&1\""
        );
        assert_eq!(task_program(&args), Some(program.clone()));
        let xml = task_xml(&env, &program, log);
        assert!(xml.contains("<UserId>PC\\ty</UserId>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<Command>%SystemRoot%\\System32\\conhost.exe</Command>"));
        assert_eq!(
            task_xml_arguments(&xml).and_then(|a| task_program(&a)),
            Some(program)
        );
        let bytes = utf16le_with_bom("<a/>");
        assert_eq!(&bytes[..4], &[0xFF, 0xFE, b'<', 0]);
    }

    #[test]
    fn launchctl_print_reads_the_jobs_own_fields() {
        assert_eq!(launchctl_job(LOADED), (Some("running".into()), Some(4242)));
        assert_eq!(
            launchctl_job("x = {\n\tstate = not running\n\t\tpid = 9\n}\n"),
            (Some("not running".into()), None)
        );
    }

    #[test]
    fn macos_install_writes_the_plist_and_bootstraps() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env(&tmp, Platform::MacOs);
        let program = exe(&env);
        let fake = Fake::default();
        fake.once(PRINT, 113, ""); // bootout check: not loaded
        fake.once(PRINT, 113, ""); // wait for pid: not yet
        fake.always(PRINT, 0, LOADED);
        let svc = Service::new(&env, &fake).unwrap().with_uid(501);
        let status = svc.install(&program).unwrap();
        let plist = env
            .home
            .join("Library")
            .join("LaunchAgents")
            .join("io.github.tyevco.cswap.auto.plist");
        assert!(plist.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&plist).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let calls = fake.calls();
        assert!(calls.contains(&format!(
            "/bin/launchctl bootstrap gui/501 {}",
            plist.display()
        )));
        assert!(!calls.iter().any(|c| c.contains("bootout")));
        assert!(status.installed && status.running);
        assert_eq!(status.pid, Some(4242));
        assert_eq!(status.exe.as_deref(), Some(program.as_path()));
        assert!(status.warnings.is_empty(), "{:?}", status.warnings);
        assert_eq!(status.log, env.home.join("Library/Logs/cswap-auto.log"));
    }

    #[test]
    fn macos_reinstall_boots_the_loaded_job_out_first() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env(&tmp, Platform::MacOs);
        let program = exe(&env);
        let fake = Fake::default();
        fake.once(PRINT, 0, LOADED); // loaded before
        fake.once(PRINT, 113, ""); // gone after bootout
        fake.always(PRINT, 0, LOADED);
        let svc = Service::new(&env, &fake).unwrap().with_uid(501);
        svc.install(&program).unwrap();
        let calls = fake.calls();
        let bootout = calls.iter().position(|c| c.contains("bootout")).unwrap();
        let bootstrap = calls.iter().position(|c| c.contains("bootstrap")).unwrap();
        assert!(bootout < bootstrap);
    }

    #[test]
    fn macos_bootstrap_failure_is_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env(&tmp, Platform::MacOs);
        let program = exe(&env);
        let fake = Fake::default();
        fake.always(PRINT, 113, "");
        fake.always("/bin/launchctl bootstrap", 5, "Input/output error");
        let svc = Service::new(&env, &fake).unwrap().with_uid(501);
        let err = svc.install(&program).unwrap_err().to_string();
        assert!(
            err.contains("bootstrap failed (exit 5): Input/output error"),
            "{err}"
        );
    }

    #[test]
    fn macos_stop_start_and_uninstall() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env(&tmp, Platform::MacOs);
        let program = exe(&env);
        let fake = Fake::default();
        let svc = Service::new(&env, &fake).unwrap().with_uid(501);
        // Not installed: start refuses.
        assert!(
            svc.start()
                .unwrap_err()
                .to_string()
                .contains("not installed")
        );
        fake.always(PRINT, 113, "");
        svc.install(&program).unwrap();

        fake.once(PRINT, 0, LOADED); // stop: loaded
        svc.stop().unwrap();
        assert!(
            fake.calls()
                .iter()
                .any(|c| c.ends_with("bootout gui/501/io.github.tyevco.cswap.auto"))
        );
        let plist = svc.definition_path().unwrap();
        assert!(plist.exists(), "stop keeps the plist for the next login");

        fake.once(PRINT, 0, "x = {\n\tstate = not running\n}\n");
        svc.start().unwrap();
        assert!(
            fake.calls()
                .iter()
                .any(|c| c.ends_with("kickstart gui/501/io.github.tyevco.cswap.auto"))
        );

        assert!(svc.uninstall().unwrap());
        assert!(!plist.exists());
        assert!(!svc.uninstall().unwrap());
    }

    #[test]
    fn status_warns_when_the_pinned_exe_is_gone_or_another() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env(&tmp, Platform::MacOs);
        let program = exe(&env);
        let fake = Fake::default();
        fake.always(PRINT, 113, "");
        let svc = Service::new(&env, &fake).unwrap().with_uid(501);
        svc.install(&program).unwrap();
        let other = env.home.join("other-cswap");
        std::fs::write(&other, b"x").unwrap();
        let st = svc.status(Some(&other));
        assert!(st.installed && !st.running);
        assert_eq!(st.warnings.len(), 1);
        assert!(
            st.warnings[0].contains("not this cswap"),
            "{:?}",
            st.warnings
        );
        std::fs::remove_file(&program).unwrap();
        let st = svc.status(Some(&other));
        assert!(
            st.warnings[0].contains("no longer exists"),
            "{:?}",
            st.warnings
        );
        assert!(!st.exe_exists);
        let j = st.to_json();
        assert_eq!(j["manager"], "launchd");
        assert_eq!(j["installed"], true);
        assert_eq!(j["exeExists"], false);
    }

    #[test]
    fn after_upgrade_restarts_a_running_service_and_repoints_a_moved_one() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env(&tmp, Platform::MacOs);
        let program = exe(&env);
        let fake = Fake::default();
        let svc = Service::new(&env, &fake).unwrap().with_uid(501);
        assert_eq!(svc.after_upgrade(&program).unwrap(), None);
        fake.always(PRINT, 0, LOADED);
        fake.once(PRINT, 113, "");
        fake.once(PRINT, 113, "");
        svc.install(&program).unwrap();
        let msg = svc.after_upgrade(&program).unwrap().unwrap();
        assert!(msg.contains("restarted onto the new build"), "{msg}");
        assert!(fake.calls().iter().any(|c| c.contains("kickstart -k")));

        let moved = env.home.join("cswap2");
        std::fs::write(&moved, b"bin").unwrap();
        fake.once(PRINT, 0, LOADED);
        fake.once(PRINT, 113, "");
        let msg = svc.after_upgrade(&moved).unwrap().unwrap();
        assert!(msg.contains("re-pointed"), "{msg}");
        let text = std::fs::read_to_string(svc.definition_path().unwrap()).unwrap();
        assert_eq!(plist_program(&text), Some(moved));
    }

    #[test]
    fn linux_install_enables_and_restarts_the_unit() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env(&tmp, Platform::Linux);
        let program = exe(&env);
        let fake = Fake::default();
        fake.always(
            "systemctl --user show",
            0,
            "ActiveState=active\nSubState=running\nMainPID=777\nLoadState=loaded\n",
        );
        let svc = Service::new(&env, &fake).unwrap();
        let st = svc.install(&program).unwrap();
        let unit = env.home.join(".config/systemd/user/cswap-auto.service");
        assert!(unit.is_file());
        let calls = fake.calls();
        assert_eq!(
            &calls[..3],
            [
                "systemctl --user daemon-reload",
                "systemctl --user enable cswap-auto.service",
                "systemctl --user restart cswap-auto.service",
            ]
        );
        assert!(st.running);
        assert_eq!(st.pid, Some(777));
        assert_eq!(st.state.as_deref(), Some("active"));
        assert_eq!(
            st.log,
            env.home.join(".local/share/claude-swap/cswap-auto.log")
        );

        svc.stop().unwrap();
        assert!(
            fake.calls()
                .contains(&"systemctl --user stop cswap-auto.service".to_string())
        );
        assert!(svc.uninstall().unwrap());
        assert!(!unit.exists());
        assert!(
            fake.calls()
                .contains(&"systemctl --user disable --now cswap-auto.service".to_string())
        );
    }

    #[test]
    fn linux_without_a_user_systemd_says_where_the_unit_is() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env(&tmp, Platform::Wsl);
        let program = exe(&env);
        let fake = Fake::default();
        fake.always(
            "systemctl --user daemon-reload",
            1,
            "Failed to connect to bus",
        );
        let svc = Service::new(&env, &fake).unwrap();
        let err = svc.install(&program).unwrap_err().to_string();
        assert!(err.contains("Failed to connect to bus"), "{err}");
        assert!(err.contains("The unit was written to"), "{err}");
    }

    #[test]
    fn windows_install_registers_the_task_from_xml_and_runs_it() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env(&tmp, Platform::Windows).with_var("USERNAME", "ty");
        let program = exe(&env);
        let fake = Fake::default();
        let svc = Service::new(&env, &fake).unwrap();
        assert!(svc.definition_path().is_none());
        // Before install the query fails; afterwards it answers with the XML.
        fake.once("schtasks.exe /Query", 1, "");
        assert!(!svc.is_installed());
        svc.install(&program).unwrap();
        let calls = fake.calls();
        let create = calls.iter().find(|c| c.contains("/Create")).unwrap();
        assert!(create.contains("/TN cswap-auto /XML ") && create.ends_with(" /F"));
        assert!(calls.contains(&"schtasks.exe /Run /TN cswap-auto".to_string()));
        let backup = paths::backup_root(&env);
        assert!(
            !backup.join("cswap-auto-task.xml").exists(),
            "temp XML removed"
        );

        let xml = task_xml(&env, &program, &svc.log_path());
        fake.always("schtasks.exe /Query", 0, &xml);
        let st = svc.status(Some(&program));
        assert!(st.installed && !st.running);
        assert_eq!(st.exe.as_deref(), Some(program.as_path()));
        assert_eq!(st.state.as_deref(), Some("ready"));

        // A live stamp makes it running, with the stamp's pid.
        let me = std::process::id();
        write_stamp(&env, &backup, me, Some(&program), "1.2.3").unwrap();
        let st = svc.status(Some(&program));
        assert!(st.running);
        assert_eq!(st.pid, Some(me));
        assert_eq!(st.version.as_deref(), Some("1.2.3"));
        svc.stop().unwrap();
        assert!(
            fake.calls()
                .contains(&"schtasks.exe /End /TN cswap-auto".to_string())
        );
        assert!(read_stamp(&backup).is_none());
        assert!(svc.uninstall().unwrap());
        assert!(
            fake.calls()
                .contains(&"schtasks.exe /Delete /TN cswap-auto /F".to_string())
        );
    }

    #[test]
    fn stamp_round_trip_and_guarded_clear() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env(&tmp, Platform::Linux);
        let dir = paths::backup_root(&env);
        write_stamp(&env, &dir, 12, Some(Path::new("/b/cswap")), "9.9.9").unwrap();
        let s = read_stamp(&dir).unwrap();
        assert_eq!(
            (s.pid, s.exe.as_deref(), s.version.as_deref()),
            (12, Some("/b/cswap"), Some("9.9.9"))
        );
        clear_stamp(&env, &dir, Some(13));
        assert!(read_stamp(&dir).is_some(), "another pid's stamp is kept");
        clear_stamp(&env, &dir, Some(12));
        assert!(read_stamp(&dir).is_none());
        assert!(!running_under_service(&env));
        assert!(running_under_service(&env.with_var(SERVICE_ENV, "1")));
    }

    #[test]
    fn a_large_log_is_rotated_once() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env(&tmp, Platform::Linux);
        let log = env.home.join("cswap-auto.log");
        std::fs::write(&log, vec![b'x'; (LOG_ROTATE_BYTES + 1) as usize]).unwrap();
        rotate_log(&env, &log).unwrap();
        assert!(!log.exists());
        assert!(env.home.join("cswap-auto.log.1").exists());
        std::fs::write(&log, b"small").unwrap();
        rotate_log(&env, &log).unwrap();
        assert!(log.exists());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_program_prefers_the_path_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let env0 = env(&tmp, Platform::MacOs);
        let cellar = env0.home.join("Cellar/cswap/1.0/bin");
        std::fs::create_dir_all(&cellar).unwrap();
        let real = cellar.join("cswap");
        std::fs::write(&real, b"bin").unwrap();
        let bin = env0.home.join("brew/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::os::unix::fs::symlink(&real, bin.join("cswap")).unwrap();
        let env = env0.with_var("PATH", bin.as_os_str().to_owned());
        assert_eq!(resolve_program(&env, &real), bin.join("cswap"));
        let other = env.home.join("cswap");
        std::fs::write(&other, b"bin").unwrap();
        assert_eq!(resolve_program(&env, &other), other);
    }
}
