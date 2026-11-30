//! The switcher's own files: directory setup, JSON reads and writes, and the
//! salvage copy taken before an unreadable file is replaced.

use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::{Fault, Switcher};
use crate::fsutil::{WriteOptions, atomic_write_bytes, atomic_write_text, read_text_with_retry};
use crate::{Error, Platform, Result, paths, pyjson};

/// Python's `type(x).__name__` for a decoded JSON value.
fn py_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_i64() || n.is_u64() => "int",
        Value::Number(_) => "float",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

impl Switcher {
    /// Claude Code's global config (`~/.claude.json`, or under
    /// `CLAUDE_CONFIG_DIR`), as Claude Code resolves it.
    pub fn claude_config_path(&self) -> PathBuf {
        paths::global_config_path(&self.env)
    }

    /// Whether cswap runs inside a container: `CONTAINER`/`container` set, or
    /// (off Windows) `/.dockerenv`, or a container runtime named in
    /// `/proc/1/cgroup` or `/proc/self/mountinfo`. A sandboxed [`Env`](crate::Env)
    /// answers from its variables alone: the files describe the machine the
    /// tests run on, which may itself be a container.
    pub fn is_running_in_container(&self) -> bool {
        if self.env.var_nonempty("CONTAINER").is_some()
            || self.env.var_nonempty("container").is_some()
        {
            return true;
        }
        if self.env.platform == Platform::Windows || self.env.is_sandboxed() {
            return false;
        }
        if Path::new("/.dockerenv").exists() {
            return true;
        }
        let mentions = |path: &str, words: &[&str]| {
            std::fs::read_to_string(path).is_ok_and(|c| words.iter().any(|w| c.contains(w)))
        };
        mentions(
            "/proc/1/cgroup",
            &["docker", "lxc", "containerd", "kubepods"],
        ) || mentions("/proc/self/mountinfo", &["docker", "overlay"])
    }

    /// `^[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}$`, as `re.match`
    /// reads it (a single trailing newline is allowed by `$`).
    pub fn validate_email(&self, email: &str) -> bool {
        validate_email(email)
    }

    /// Create the backup, configs and credentials directories, owner-only
    /// (0700) off Windows.
    pub fn setup_directories(&self) -> Result<()> {
        for dir in [&self.backup_dir, &self.configs_dir, &self.credentials_dir] {
            self.env.check_write(dir)?;
            std::fs::create_dir_all(dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        Ok(())
    }

    /// Read a JSON object file; `None` when it is absent, unreadable, not
    /// JSON, or not an object (each logged).
    pub fn read_json(&self, path: &Path) -> Option<Map<String, Value>> {
        self.read_json_impl(path, false).ok().flatten()
    }

    /// Read a JSON object file; `None` only when it is ABSENT.
    ///
    /// A file that is there but cannot be read, parsed, or is not an object
    /// is [`Error::Config`]: absent is a genuine empty start, unreadable is a
    /// file that must not be overwritten unread. Measured on the plain switch
    /// path: a torn `~/.claude.json` read as absent, and the one-key backup
    /// config was written over the user's whole file (`projects`,
    /// `mcpServers`, `userID` gone).
    pub fn read_json_strict(&self, path: &Path) -> Result<Option<Map<String, Value>>> {
        self.read_json_impl(path, true)
    }

    fn read_json_impl(&self, path: &Path, strict: bool) -> Result<Option<Map<String, Value>>> {
        if !path.exists() {
            return Ok(None);
        }
        let shown = path.display();
        let parsed = match read_text_with_retry(path) {
            Ok(text) => serde_json::from_str::<Value>(&text).map_err(|e| e.to_string()),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => Err(e.to_string()),
            Err(e) => {
                log::warn!("Could not read {shown}: {e}");
                if strict {
                    return Err(Error::Config(format!(
                        "{shown} exists but could not be read ({e}). Fix what is \
                         blocking the read, then retry."
                    )));
                }
                return Ok(None);
            }
        };
        match parsed {
            Ok(Value::Object(map)) => Ok(Some(map)),
            Ok(other) => {
                let kind = py_type_name(&other);
                log::warn!("{shown} holds {kind}, not a JSON object");
                if strict {
                    return Err(Error::Config(format!(
                        "{shown} holds {kind}, not a JSON object. Repair or move it, then retry."
                    )));
                }
                Ok(None)
            }
            Err(e) => {
                log::warn!("Invalid JSON in {shown}");
                if strict {
                    return Err(Error::Config(format!(
                        "{shown} exists but could not be parsed ({e}). Repair or \
                         move it, then retry — refusing to overwrite it unread."
                    )));
                }
                Ok(None)
            }
        }
    }

    /// Write a JSON file atomically: a 0600 temp beside the target, renamed
    /// over it (through a symlink, never over it).
    ///
    /// The mode goes on the temp, so the rename is the final commit and
    /// nothing can fail after the file is published; a publish that fails
    /// removes the temp. Python refuses NaN and infinity here because
    /// Claude Code's `JSON.parse` rejects them; a `serde_json::Value` cannot
    /// hold either, so nothing reaching this function can carry one.
    pub fn write_json(&self, path: &Path, data: &Map<String, Value>) -> Result<()> {
        self.fault(Fault::WriteJson { path })?;
        let text = pyjson::dumps_indent2(&Value::Object(data.clone()));
        atomic_write_text(&self.env, path, &text, WriteOptions::default())
    }

    /// Copy an unreadable file aside before it is replaced; the copy's path.
    ///
    /// The bytes survive and the user knows:
    ///
    /// - MODE: written through [`atomic_write_bytes`], 0600 from creation. A
    ///   plain copy keeps the source mode, and a 0644 `~/.claude.json` holding
    ///   `primaryApiKey` left the secret world-readable in a file cswap made.
    /// - COLLISION: the stamp has one-second resolution, so a counter suffix
    ///   keeps two failed switches in one second from sharing one file.
    /// - NAME: an integer epoch stamp, as `credentials`' `.corrupt-` aside
    ///   uses; an ISO stamp carries `:`, which a Windows filename refuses
    ///   (measured on CI: the copy raised and the switch aborted).
    /// - VISIBILITY: the message goes to `warnings_out` (the `--json`
    ///   envelope) and, with `emit_output`, to the console too.
    ///
    /// [`Error::Switch`] when the copy cannot be written: aborting beats
    /// destroying the file.
    pub fn salvage_unreadable(
        &self,
        path: &Path,
        emit_output: bool,
        warnings_out: &mut Vec<String>,
    ) -> Result<PathBuf> {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let stem = format!("{name}.unreadable-{}", self.now().floor() as i64);
        let mut salvage = path.with_file_name(&stem);
        let mut n = 1;
        while salvage.exists() {
            salvage = path.with_file_name(format!("{stem}.{n}"));
            n += 1;
        }
        let copied = std::fs::read(path).map_err(Error::from).and_then(|bytes| {
            atomic_write_bytes(&self.env, &salvage, &bytes, WriteOptions::default())
        });
        match copied {
            Ok(()) => {}
            Err(Error::Io(e)) => {
                return Err(Error::Switch(format!(
                    "{} could not be parsed and the salvage copy failed ({e}); \
                     aborting rather than destroying it",
                    path.display()
                )));
            }
            Err(e) => return Err(e),
        }
        let salvage_name = salvage
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let msg = format!("{name} could not be parsed — a copy was kept at {salvage_name}");
        log::warn!(
            "{} could not be parsed; a copy was kept at {} before it was replaced",
            path.display(),
            salvage.display()
        );
        warnings_out.push(msg.clone());
        if emit_output {
            self.console.warning(&msg);
        }
        Ok(salvage)
    }
}

/// See [`Switcher::validate_email`].
pub fn validate_email(email: &str) -> bool {
    let email = email.strip_suffix('\n').unwrap_or(email);
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    let local_ok = |c: char| c.is_ascii_alphanumeric() || "._%+-".contains(c);
    let domain_ok = |c: char| c.is_ascii_alphanumeric() || ".-".contains(c);
    if local.is_empty() || !local.chars().all(local_ok) || !domain.chars().all(domain_ok) {
        return false;
    }
    match domain.rfind('.') {
        Some(i) if i >= 1 => {
            let tld = &domain[i + 1..];
            tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic())
        }
        _ => false,
    }
}
