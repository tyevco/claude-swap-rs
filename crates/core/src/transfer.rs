//! Export and import of account data. Ports `transfer.py`.
//!
//! Moves the OAuth credentials and config across machines in a portable JSON
//! envelope (format [`FORMAT_VERSION`]). No encryption is built in: people
//! compose their own (`cswap export - | gpg -c > out.gpg`).
//!
//! The envelope:
//!
//! ```json
//! {"version": 1, "exportedAt": "…", "exportedFrom": "macos", "swapVersion": "…",
//!  "encrypted": false, "activeAccountNumber": 2,
//!  "accounts": [{"number", "email", "uuid", "organizationUuid", "organizationName",
//!                "added", "credentials", "config", "kind"?, "alias"?}]}
//! ```
//!
//! `credentials` is the account's own `{claudeAiOauth}` login (or the raw
//! `sk-ant-…` string of an API-key account, with `"kind": "api_key"`), and
//! `config` is `{oauthAccount}`; `full` keeps both whole. Per-account policy
//! (`disabled`, `fallback`, `threshold`, `priority`) does not travel.
//!
//! [`import_usage`] is the other direction of a hand-over: it adopts usage
//! readings another machine printed with `cswap list --json`.
//!
//! Human output goes to the switcher's stderr, so stdout stays pure JSON when
//! the envelope is piped (`-`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::credentials::looks_like_api_key;
use crate::fsutil::{WriteOptions, atomic_write_text};
use crate::json_output::{SCHEMA_VERSION as JSON_SCHEMA_VERSION, usage_from_json};
use crate::models::{get_timestamp, normalize_alias};
use crate::oauth::credential_fingerprint;
use crate::pyjson;
use crate::switcher::Switcher;
use crate::switcher::roster::{SequenceData, accounts_of, str_field, touch};
use crate::usage_store::Identities;
use crate::{Env, Error, Result};

/// The envelope format this build writes and accepts.
pub const FORMAT_VERSION: i64 = 1;

/// The version written as `swapVersion`.
pub const SWAP_VERSION: &str = env!("CARGO_PKG_VERSION");

fn transfer_error(msg: impl Into<String>) -> Error {
    Error::Transfer(msg.into())
}

/// `Path(text).expanduser()`: a leading `~` or `~/` is the home directory.
pub fn expand_user(env: &Env, text: &str) -> PathBuf {
    if text == "~" {
        return env.home.clone();
    }
    if let Some(rest) = text
        .strip_prefix("~/")
        .or_else(|| text.strip_prefix("~\\").filter(|_| cfg!(windows)))
    {
        return env.home.join(rest);
    }
    PathBuf::from(text)
}

/// Python's `type(x).__name__` for a JSON value.
fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// An integer (not a bool, not a float), as Python's `isinstance(x, int)`
/// without `bool`.
fn as_int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) if !n.is_f64() => n.as_i64(),
        _ => None,
    }
}

/// A truthy string field, or `""`.
fn str_or_empty<'a>(obj: &'a Map<String, Value>, key: &str) -> &'a str {
    obj.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Parse text that must decode to a JSON object.
fn parse_payload(text: &str, label: &str) -> Result<Map<String, Value>> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(transfer_error(format!("{label} must be a JSON object"))),
        Err(e) => Err(transfer_error(format!("{label} is not valid JSON: {e}"))),
    }
}

/// Reduce a parsed `~/.claude.json` to the one key a switch reads back,
/// `oauthAccount`. Stripping the rest keeps transfers small and keeps the
/// source machine's identity (`userID`, `anonymousId`, absolute paths, cached
/// feature flags) out of the destination.
fn slim_config(config: Map<String, Value>, label: &str) -> Result<Map<String, Value>> {
    match config.get("oauthAccount") {
        Some(oauth @ Value::Object(_)) => {
            let mut out = Map::new();
            out.insert("oauthAccount".into(), oauth.clone());
            Ok(out)
        }
        _ => Err(transfer_error(format!(
            "{label} is missing oauthAccount — cannot export"
        ))),
    }
}

/// Reduce an OAuth credential object to the account's own login.
///
/// The siblings of `claudeAiOauth` are either machine-shared MCP/plugin OAuth
/// state (owned by whichever machine the export lands on, and replaced from
/// the live credential at activation anyway, #135) or device-bound
/// (`trustedDeviceToken`), meaningless off-device. Both are secret surface
/// with no cross-machine value. A legacy shape without `claudeAiOauth`
/// exports verbatim; `full` (a same-PC backup) keeps the whole blob.
fn slim_credentials(creds: Map<String, Value>) -> Map<String, Value> {
    match creds.get("claudeAiOauth") {
        None => creds,
        Some(login) => {
            let mut out = Map::new();
            out.insert("claudeAiOauth".into(), login.clone());
            out
        }
    }
}

/// Validate an imported account's fields before any filename is built from
/// them: the email and slot number become backup file names, so they are
/// constrained first (path traversal). Returns `(email, slot)`.
fn validate_imported_account<'a>(
    sw: &Switcher,
    account: &'a Value,
) -> Result<(&'a Map<String, Value>, String, String)> {
    let Value::Object(account) = account else {
        return Err(transfer_error("account entry must be a JSON object"));
    };
    let raw_email = account.get("email").unwrap_or(&Value::Null);
    let email = match raw_email {
        Value::String(e) if sw.validate_email(e) => e.clone(),
        other => {
            return Err(transfer_error(format!(
                "invalid or missing email in imported account: {}",
                pyjson::repr(other)
            )));
        }
    };
    let raw_number = account.get("number").unwrap_or(&Value::Null);
    let number = match as_int(raw_number) {
        Some(n) if n >= 1 => n,
        _ => {
            return Err(transfer_error(format!(
                "invalid slot number in imported account ({email}): {}",
                pyjson::repr(raw_number)
            )));
        }
    };
    // A list or object here would break the identity key, the composite
    // matching and `sequence.json`.
    for field in [
        "organizationUuid",
        "organizationName",
        "uuid",
        "added",
        "alias",
    ] {
        if let Some(v) = account.get(field)
            && !v.is_null()
            && !v.is_string()
        {
            return Err(transfer_error(format!(
                "{field} for {email} must be a string, got {}",
                type_name(v)
            )));
        }
    }
    if let Some(Value::String(alias)) = account.get("alias")
        && let Err(e) = normalize_alias(alias)
    {
        return Err(transfer_error(format!("invalid alias for {email}: {e}")));
    }
    Ok((account, email, number.to_string()))
}

/// Export accounts to a file, or to the switcher's stdout when `destination`
/// is `-`.
///
/// `account` (a slot number, email or alias) exports that one account; a
/// missing backup is then an error ([`Error::CredentialRead`] or
/// [`Error::Config`]). Exporting every account skips a slot whose backup is
/// missing, with a line on stderr, so one damaged slot does not spoil the
/// backup. The active account's credential and config come from the live
/// login, which is fresher than its backup.
///
/// `full` keeps each account's whole `~/.claude.json` snapshot and whole
/// credential object (a same-PC backup); otherwise only `oauthAccount` and
/// the account's own `claudeAiOauth` login go out.
///
/// The destination is a path the user typed, often in a shared directory
/// such as `/tmp`, so it is written 0600 from creation by temp file and
/// rename, and a symlink there is replaced rather than followed: a link
/// planted by another local user must not redirect refresh tokens onto a
/// file of their choosing (in a sticky directory a foreign entry makes the
/// rename fail, which is the right outcome).
pub fn export_accounts(
    sw: &Switcher,
    destination: &str,
    account: Option<&str>,
    full: bool,
) -> Result<()> {
    let data = sw.get_sequence_data_migrated()?.unwrap_or_default();
    let accounts_map = match accounts_of(&data) {
        Some(a) if !a.is_empty() => a,
        _ => {
            return Err(transfer_error(
                "no accounts to export — run cswap --add-account first",
            ));
        }
    };

    let target_nums: Vec<String> = match account {
        Some(identifier) => match sw.resolve_account_identifier(identifier)? {
            Some(n) if accounts_map.contains_key(&n) => vec![n],
            _ => return Err(transfer_error(format!("account not found: {identifier}"))),
        },
        None => {
            let mut nums: Vec<String> = accounts_map.keys().cloned().collect();
            nums.sort_by_key(|n| n.parse::<i64>().unwrap_or(i64::MAX));
            nums
        }
    };
    let explicit = account.is_some();

    // The live login has fresher tokens than its backup.
    let current = sw.get_current_account();

    let empty = Map::new();
    let mut payload: Vec<Value> = Vec::new();
    for num in &target_nums {
        let record = accounts_map
            .get(num)
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let email = str_or_empty(record, "email");
        let org_uuid = str_or_empty(record, "organizationUuid");
        let is_active = current
            .as_ref()
            .is_some_and(|(e, o)| e == email && o == org_uuid);

        let (creds_text, config_text) = if is_active {
            let creds = sw
                .read_credentials()
                .filter(|c| !c.is_empty())
                .ok_or_else(|| {
                    Error::CredentialRead(format!(
                        "failed to read live credentials for active account {email}"
                    ))
                })?;
            let config_path = sw.claude_config_path();
            if !config_path.exists() {
                return Err(Error::Config("Claude config file not found".into()));
            }
            (creds, std::fs::read_to_string(&config_path)?)
        } else {
            let creds = sw.read_account_credentials(num, email);
            let config = sw.read_account_config(num, email)?;
            if creds.is_empty() || config.is_empty() {
                if explicit {
                    if creds.is_empty() {
                        return Err(Error::CredentialRead(format!(
                            "no backup credentials found for account {num} ({email})"
                        )));
                    }
                    return Err(Error::Config(format!(
                        "no backup config found for account {num} ({email})"
                    )));
                }
                sw.console.err_line(&format!(
                    "Skipping Account-{num} ({email}): no stored credentials/config — \
                     re-add with: cswap --add-account --slot {num}"
                ));
                continue;
            }
            (creds, config)
        };

        let mut config = parse_payload(&config_text, &format!("config for {email}"))?;
        if !full {
            config = slim_config(config, &format!("config for {email}"))?;
        }

        // An API-key account stores the raw `sk-ant-…` string, not OAuth
        // JSON: carry it verbatim and tag the kind, so import restores it
        // as-is.
        let is_api_key = looks_like_api_key(Some(&creds_text));
        let credentials = if is_api_key {
            Value::String(creds_text.trim().to_owned())
        } else {
            let mut creds = parse_payload(&creds_text, &format!("credentials for {email}"))?;
            if !full {
                creds = slim_credentials(creds);
            }
            Value::Object(creds)
        };
        let mut entry = Map::new();
        entry.insert(
            "number".into(),
            num.parse::<i64>()
                .map(Value::from)
                .unwrap_or_else(|_| Value::String(num.clone())),
        );
        entry.insert("email".into(), email.into());
        entry.insert(
            "uuid".into(),
            record.get("uuid").cloned().unwrap_or_else(|| "".into()),
        );
        entry.insert("organizationUuid".into(), org_uuid.into());
        entry.insert(
            "organizationName".into(),
            str_or_empty(record, "organizationName").into(),
        );
        entry.insert(
            "added".into(),
            record.get("added").cloned().unwrap_or_else(|| "".into()),
        );
        entry.insert("credentials".into(), credentials);
        entry.insert("config".into(), Value::Object(config));
        if is_api_key {
            entry.insert("kind".into(), "api_key".into());
        }
        if let Some(alias) = record.get("alias").filter(|a| truthy(a)) {
            entry.insert("alias".into(), alias.clone());
        }
        payload.push(Value::Object(entry));
    }

    if payload.is_empty() {
        return Err(transfer_error(
            "no exportable accounts — all managed slots are missing stored \
             credentials/config. Re-add with: cswap --add-account --slot <number>",
        ));
    }

    // activeAccountNumber travels only when that slot is in the payload, or
    // an import would point at an account that is not there.
    let exported: HashSet<i64> = payload
        .iter()
        .filter_map(|a| a.get("number").and_then(as_int))
        .collect();
    let active = data
        .get("activeAccountNumber")
        .and_then(as_int)
        .filter(|n| exported.contains(n))
        .map_or(Value::Null, Value::from);

    let count = payload.len();
    let mut envelope = Map::new();
    envelope.insert("version".into(), FORMAT_VERSION.into());
    envelope.insert("exportedAt".into(), get_timestamp(&sw.env).into());
    envelope.insert("exportedFrom".into(), sw.env.platform.as_str().into());
    envelope.insert("swapVersion".into(), SWAP_VERSION.into());
    envelope.insert("encrypted".into(), false.into());
    envelope.insert("activeAccountNumber".into(), active);
    envelope.insert("accounts".into(), Value::Array(payload));
    let serialized = pyjson::dumps_indent2(&Value::Object(envelope));

    if destination == "-" {
        sw.console.line(&serialized);
        return Ok(());
    }
    let out_path = expand_user(&sw.env, destination);
    write_export(&sw.env, &out_path, &format!("{serialized}\n"))?;
    sw.console.err_line(&format!(
        "Exported {count} account(s) to {}",
        out_path.display()
    ));
    Ok(())
}

/// Python truthiness for a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Write the export: 0600 from creation, atomic, and onto the link itself
/// when the path is a symlink (see [`export_accounts`]).
fn write_export(env: &Env, path: &Path, content: &str) -> Result<()> {
    if path.is_dir() {
        return Err(transfer_error(format!(
            "export destination must be a file path, not a directory: {}",
            path.display()
        )));
    }
    atomic_write_text(
        env,
        path,
        content,
        WriteOptions {
            mode: 0o600,
            follow_symlinks: false,
        },
    )
}

/// The decrypt hint for bytes that are not UTF-8: `cswap export - | gpg -c >
/// backup.gpg` is a documented recipe, so such bytes are quite possibly that
/// backup handed back without being decrypted first.
const DECRYPT_HINT: &str = "gpg -d backup.gpg | cswap --import -";

/// Read an import source: all of `stdin` for `-`, else the file at `source`.
fn read_import_source(env: &Env, source: &str, stdin: &mut dyn Read) -> Result<String> {
    if source == "-" {
        let mut bytes = Vec::new();
        stdin.read_to_end(&mut bytes)?;
        return String::from_utf8(bytes).map_err(|_| {
            transfer_error(format!(
                "piped input is not UTF-8 text — decrypt an encrypted backup first \
                 (e.g. {DECRYPT_HINT})"
            ))
        });
    }
    let path = expand_user(env, source);
    if !path.exists() {
        return Err(transfer_error(format!(
            "import file not found: {}",
            path.display()
        )));
    }
    // Checked up front: reading a directory fails differently on POSIX and
    // Windows.
    if path.is_dir() {
        return Err(transfer_error(format!(
            "import source must be a file path, not a directory: {}",
            path.display()
        )));
    }
    let bytes = std::fs::read(&path)
        .map_err(|e| transfer_error(format!("could not read {}: {e}", path.display())))?;
    String::from_utf8(bytes).map_err(|_| {
        transfer_error(format!(
            "{} is not UTF-8 text — if it is an encrypted backup, decrypt it first \
             (e.g. {DECRYPT_HINT})",
            path.display()
        ))
    })
}

/// One validated account of an envelope, ready to write.
struct Incoming {
    email: String,
    exported_num: String,
    org_uuid: String,
    org_name: String,
    uuid: String,
    added: String,
    api_key: bool,
    alias: Option<String>,
    creds_text: String,
    config_text: String,
}

/// What happened to one account of an import.
enum Outcome {
    Imported,
    /// `--force` over an existing slot; whether its row held a dead-token
    /// strike, and whether the import carries the generation it condemned.
    Overwrote {
        had_strike: bool,
        same_generation: bool,
    },
    /// A plain import replaced a slot quarantined as refresh-token-dead.
    Replaced,
}

/// Import accounts from a file, or from `stdin` when `source` is `-`.
///
/// Every account is validated before anything is written: a malformed
/// account later in the list must not leave earlier ones half-imported. An
/// account already managed here (same email and organization) is skipped
/// unless `force`, which overwrites that local slot in place, whatever slot
/// the envelope names. A plain import still replaces a slot whose
/// identity-matched usage row is quarantined as refresh-token-dead (issue
/// #136): the verdict normally postdates the slot's last credential write,
/// so the heal targets credentials that failed after being stored. A new
/// account takes its exported slot number when free, else the next one.
///
/// Writes go through the switcher's backup writers, which invalidate the
/// slot's session profile; every write lifts the slot's dead-token
/// quarantine. On a home with no recorded active account, the envelope's
/// active account (where it landed here) becomes the active one.
///
/// Refuses ([`Error::Transfer`]) another format version, an `encrypted`
/// envelope, and input that is not UTF-8 (with a hint to decrypt first).
pub fn import_accounts(
    sw: &Switcher,
    source: &str,
    stdin: &mut dyn Read,
    force: bool,
) -> Result<()> {
    let text = read_import_source(&sw.env, source, stdin)?;
    let envelope = match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(m)) => m,
        Ok(_) => return Err(transfer_error("export file must be a JSON object")),
        Err(e) => {
            return Err(transfer_error(format!(
                "export file is not valid JSON: {e}"
            )));
        }
    };

    let version = envelope.get("version").unwrap_or(&Value::Null);
    if !version.as_f64().is_some_and(|v| v == FORMAT_VERSION as f64) {
        return Err(transfer_error(format!(
            "unsupported export version: {} (expected {FORMAT_VERSION})",
            pyjson::repr(version)
        )));
    }
    if envelope.get("encrypted") == Some(&Value::Bool(true)) {
        return Err(transfer_error(
            "encrypted exports are not supported in this version — decrypt before \
             piping (e.g. gpg -d backup.gpg | cswap --import -)",
        ));
    }
    let accounts = match envelope.get("accounts") {
        Some(Value::Array(a)) if !a.is_empty() => a,
        _ => return Err(transfer_error("export file has no accounts to import")),
    };

    // Pass 1: validate every account before any write.
    let local = sw.get_sequence_data_migrated()?.unwrap_or_default();
    let mut local_aliases: HashMap<String, (String, String)> = HashMap::new();
    for acc in accounts_of(&local).into_iter().flat_map(|a| a.values()) {
        let Some(acc) = acc.as_object() else { continue };
        if let Some(alias) = acc
            .get("alias")
            .and_then(Value::as_str)
            .filter(|a| !a.is_empty())
        {
            local_aliases.insert(
                alias.to_lowercase(),
                (
                    str_field(acc, "email").to_owned(),
                    str_field(acc, "organizationUuid").to_owned(),
                ),
            );
        }
    }
    let mut incoming: Vec<Incoming> = Vec::new();
    let mut seen_keys: HashSet<(String, String)> = HashSet::new();
    let mut seen_aliases: HashSet<String> = HashSet::new();
    for raw in accounts {
        let (raw, email, exported_num) = validate_imported_account(sw, raw)?;
        let org_uuid = str_or_empty(raw, "organizationUuid").to_owned();
        let Some(Value::Object(config)) = raw.get("config") else {
            return Err(transfer_error(format!(
                "config for {email} must be a JSON object"
            )));
        };
        // An API-key account carries a raw string, an OAuth account an object.
        let creds = raw.get("credentials").unwrap_or(&Value::Null);
        let api_key =
            raw.get("kind").and_then(Value::as_str) == Some("api_key") || creds.is_string();
        let creds_text = if api_key {
            match creds {
                Value::String(key) if looks_like_api_key(Some(key)) => key.trim().to_owned(),
                _ => {
                    return Err(transfer_error(format!(
                        "API-key credentials for {email} must be a raw sk-ant-… key \
                         (not an OAuth token)"
                    )));
                }
            }
        } else {
            if !creds.is_object() {
                return Err(transfer_error(format!(
                    "credentials for {email} must be a JSON object"
                )));
            }
            pyjson::dumps(creds)
        };
        if !seen_keys.insert((email.clone(), org_uuid.clone())) {
            return Err(transfer_error(format!(
                "duplicate account in export: {email} (org={})",
                if org_uuid.is_empty() {
                    "personal"
                } else {
                    &org_uuid
                }
            )));
        }

        let mut alias = None;
        if let Some(raw_alias) = raw
            .get("alias")
            .and_then(Value::as_str)
            .filter(|a| !a.is_empty())
        {
            // Validated above.
            let key = normalize_alias(raw_alias)
                .map_err(|e| transfer_error(format!("invalid alias for {email}: {e}")))?;
            if !seen_aliases.insert(key.clone()) {
                return Err(transfer_error(format!("duplicate alias in export: {key}")));
            }
            match local_aliases.get(&key) {
                Some(owner) if *owner != (email.clone(), org_uuid.clone()) => {
                    sw.console.err_line(&format!(
                        "Warning: alias '{key}' for {email} already used by an existing \
                         account, dropping the imported alias"
                    ));
                }
                _ => alias = Some(key),
            }
        }

        let added = str_or_empty(raw, "added");
        incoming.push(Incoming {
            exported_num,
            org_name: str_or_empty(raw, "organizationName").to_owned(),
            uuid: str_or_empty(raw, "uuid").to_owned(),
            added: if added.is_empty() {
                get_timestamp(&sw.env)
            } else {
                added.to_owned()
            },
            api_key,
            alias,
            creds_text,
            config_text: pyjson::dumps_indent2(&Value::Object(config.clone())),
            email,
            org_uuid,
        });
    }

    // Pass 2: writes. What fails from here is environmental (disk,
    // Keychain), not the file.
    sw.setup_directories()?;
    sw.init_sequence_file()?;

    let (mut imported, mut skipped, mut overwritten, mut replaced) = (0, 0, 0, 0);
    let mut written_slots: BTreeSet<String> = BTreeSet::new();

    // Where the envelope's active account landed here. Its raw slot number
    // may already hold an unrelated local account.
    let envelope_active = envelope
        .get("activeAccountNumber")
        .and_then(as_int)
        .map(|n| n.to_string());
    let mut resolved_active: Option<String> = None;

    for entry in &incoming {
        let is_envelope_active = envelope_active.as_deref() == Some(entry.exported_num.as_str());

        // Re-read each time so each write sees the previous ones.
        let mut data = sw
            .get_sequence_data_migrated()?
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| empty_roster(sw));
        let existing = Switcher::find_account_slot(&data, &entry.email, &entry.org_uuid);

        let (target, outcome) = if let Some(slot) = existing {
            let outcome = if force {
                // Read the row before the write lifts the strike, so the
                // "Overwrote" line can say it was lifted (issue #218).
                // Identity-guarded: a foreign row reads blank.
                let ident: Identities =
                    [(slot.clone(), (entry.email.clone(), entry.org_uuid.clone()))].into();
                let row = sw
                    .usage_store()
                    .entries::<&str>(&ident, &[])
                    .remove(&slot)
                    .unwrap_or_default();
                Outcome::Overwrote {
                    had_strike: row.auth_dead_strikes > 0,
                    same_generation: row.struck_fingerprint.is_some()
                        && credential_fingerprint(&entry.creds_text) == row.struck_fingerprint,
                }
            } else if sw.slot_token_dead(&slot, &entry.email)? {
                // The narrow auto-heal (issue #136). Identity-guarded, so a
                // healthy slot still needs --force; never triggered by the
                // live store's "no credentials" state, which says nothing
                // about the backup.
                Outcome::Replaced
            } else {
                sw.console.err_line(&format!(
                    "Skipped {} (already exists, use --force)",
                    entry.email
                ));
                skipped += 1;
                // Skipped, but the envelope's active account exists here.
                if is_envelope_active {
                    resolved_active = Some(slot);
                }
                continue;
            };
            // The backup write invalidates the slot's idle session profile,
            // so the next `cswap run` re-bootstraps from the import. A live
            // session keeps running on its own copy.
            let live = sw.live_session_pids(&slot, &entry.email);
            if !live.is_empty() {
                let pids: Vec<String> = live.iter().map(i64::to_string).collect();
                sw.console.err_line(&format!(
                    "Warning: {} (slot {slot}) has a live session-mode instance (PID {}); \
                     its session profile keeps the pre-import credentials until it is \
                     restarted via 'cswap run'.",
                    entry.email,
                    pids.join(", ")
                ));
            }
            (slot, outcome)
        } else {
            let taken = accounts_of(&data).is_some_and(|a| a.contains_key(&entry.exported_num));
            let slot = if taken {
                sw.get_next_account_number()?.to_string()
            } else {
                entry.exported_num.clone()
            };
            (slot, Outcome::Imported)
        };

        sw.write_account_credentials(&target, &entry.email, &entry.creds_text)?;
        sw.write_account_config(&target, &entry.email, &entry.config_text)?;
        // Every import write brings credential material whose earlier auth
        // verdict no longer applies, so the slot's quarantine is lifted, for
        // a new slot too: `remove` does not prune usage.json, and a removed
        // identity re-imported into its old slot would otherwise stay
        // quarantined (issue #138).
        let ident: Identities = [(
            target.clone(),
            (entry.email.clone(), entry.org_uuid.clone()),
        )]
        .into();
        sw.usage_store()
            .clear_dead_token(std::slice::from_ref(&target), &ident, None)?;

        let mut record = Map::new();
        record.insert("email".into(), entry.email.clone().into());
        record.insert("uuid".into(), entry.uuid.clone().into());
        record.insert("organizationUuid".into(), entry.org_uuid.clone().into());
        record.insert("organizationName".into(), entry.org_name.clone().into());
        record.insert("added".into(), entry.added.clone().into());
        if entry.api_key {
            record.insert("kind".into(), "api_key".into());
        }
        if let Some(alias) = &entry.alias {
            record.insert("alias".into(), alias.clone().into());
        }
        insert_record(&mut data, &target, record);
        touch(sw, &mut data);
        sw.write_json(&sw.sequence_file, &data)?;

        if is_envelope_active {
            resolved_active = Some(target.clone());
        }
        written_slots.insert(target.clone());

        match outcome {
            Outcome::Overwrote {
                had_strike,
                same_generation,
            } => {
                sw.console
                    .err_line(&format!("Overwrote {} (slot {target})", entry.email));
                if had_strike {
                    // A store fact: for the active slot the next poll may
                    // still use the live credentials.
                    sw.console
                        .err_line("  └ cleared this slot's stored dead-token strike");
                    if same_generation {
                        // Strikes also come from no_refresh_token, where the
                        // condemned blob fingerprints by content: no claim
                        // about refresh tokens or invalid_grant.
                        sw.console.err_line(
                            "  └ this import holds the same credential generation the strike \
                             condemned; another permanent auth failure will quarantine it \
                             again — recover with a newer export or a re-login",
                        );
                    }
                }
                overwritten += 1;
            }
            Outcome::Replaced => {
                // The observed trigger (the verdict), not a claim about the
                // token: a stale verdict can sit over newer working creds.
                sw.console.err_line(&format!(
                    "Replaced {} (slot {target} was quarantined: refresh token dead)",
                    entry.email
                ));
                replaced += 1;
            }
            Outcome::Imported => {
                sw.console
                    .err_line(&format!("Imported {} → slot {target}", entry.email));
                imported += 1;
            }
        }
    }

    // On a home with no active selection, the envelope's active account
    // becomes active, at the slot it resolved to here. An existing choice
    // is left alone.
    let final_data = sw.get_sequence_data()?;
    if let Some(mut final_data) = final_data.clone()
        && unset_active(final_data.get("activeAccountNumber"))
        && let Some(slot) = &resolved_active
        && let Ok(n) = slot.parse::<i64>()
    {
        final_data.insert("activeAccountNumber".into(), n.into());
        touch(sw, &mut final_data);
        sw.write_json(&sw.sequence_file, &final_data)?;
    }

    // "replaced" has its own count: "I forced this" and "cswap healed this"
    // must be told apart. Shown only when it happened.
    let mut summary =
        format!("Done: {imported} imported, {overwritten} overwritten, {skipped} skipped");
    if replaced > 0 {
        summary.push_str(&format!(", {replaced} replaced (dead token)"));
    }
    sw.console.err_line(&summary);

    // The backup of the current live login was just rewritten: a plain
    // switch would back the (possibly stale) live credentials up over it
    // (issue #79), so point at the explicit activation.
    if let (Some((email, org)), Some(data)) = (sw.get_current_account(), &final_data)
        && let Some(live_slot) = Switcher::find_account_slot(data, &email, &org)
        && written_slots.contains(&live_slot)
    {
        sw.console.err_line(&format!(
            "Note: {email} is your current live login — activate the imported credentials \
             with: cswap --switch-to {live_slot} --force"
        ));
    }
    Ok(())
}

/// `activeAccountNumber in (None, 0)`.
fn unset_active(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => true,
        Some(Value::Number(n)) => n.as_f64() == Some(0.0),
        _ => false,
    }
}

fn empty_roster(sw: &Switcher) -> SequenceData {
    let mut data = Map::new();
    data.insert("activeAccountNumber".into(), Value::Null);
    data.insert("lastUpdated".into(), get_timestamp(&sw.env).into());
    data.insert("sequence".into(), Value::Array(Vec::new()));
    data.insert("accounts".into(), Value::Object(Map::new()));
    data
}

/// Put `record` at slot `num` and add the slot to `sequence`, kept sorted.
fn insert_record(data: &mut SequenceData, num: &str, record: Map<String, Value>) {
    if !data.get("accounts").is_some_and(Value::is_object) {
        data.insert("accounts".into(), Value::Object(Map::new()));
    }
    if let Some(Value::Object(accounts)) = data.get_mut("accounts") {
        accounts.insert(num.to_owned(), Value::Object(record));
    }
    if !data.get("sequence").is_some_and(Value::is_array) {
        data.insert("sequence".into(), Value::Array(Vec::new()));
    }
    let n: i64 = num.parse().unwrap_or_default();
    if let Some(Value::Array(seq)) = data.get_mut("sequence")
        && !seq.iter().any(|v| as_int(v) == Some(n))
    {
        seq.push(n.into());
        seq.sort_by(|a, b| {
            let key = |v: &Value| v.as_f64().unwrap_or(f64::INFINITY);
            key(a).total_cmp(&key(b))
        });
    }
}

/// Adopt usage readings another machine took, from its `cswap list --json`
/// (a file, or `stdin` when `source` is `-`).
///
/// For machines that hold the same accounts: when they share a login (moved
/// with export and import) or the account is budgeted per account rather
/// than per token (see [`crate::poll_policy`]), every machine polling it
/// spends one usage-endpoint budget, so a script can let one machine poll and
/// hand its readings to the rest.
///
/// Each row with decision-grade usage (`usageStatus` `"ok"`) is matched to a
/// local slot by (email, organizationUuid), the key import uses, and handed
/// to [`crate::usage_store::UsageStore::adopt`] with `usageAgeSeconds` as its
/// age. Rows without usage, and accounts not managed here, are skipped. With
/// `hold_s`, no local collector fetches the matched accounts for that long
/// (bounded; see `adopt`); `Some(0.0)` lifts an earlier hold, `None` keeps
/// it. Every row is validated before any is adopted.
pub fn import_usage(
    sw: &Switcher,
    source: &str,
    stdin: &mut dyn Read,
    hold_s: Option<f64>,
) -> Result<()> {
    let text = if source == "-" {
        let mut bytes = Vec::new();
        stdin.read_to_end(&mut bytes)?;
        String::from_utf8(bytes).map_err(|_| transfer_error("piped input is not UTF-8 text"))?
    } else {
        let path = expand_user(&sw.env, source);
        if !path.exists() {
            return Err(transfer_error(format!(
                "usage file not found: {}",
                path.display()
            )));
        }
        String::from_utf8(std::fs::read(&path)?)
            .map_err(|_| transfer_error(format!("{} is not UTF-8 text", path.display())))?
    };

    let document = parse_payload(&text, "usage document")?;
    let version = document.get("schemaVersion").unwrap_or(&Value::Null);
    if !version
        .as_f64()
        .is_some_and(|v| v == JSON_SCHEMA_VERSION as f64)
    {
        return Err(transfer_error(format!(
            "unsupported usage document schemaVersion: {} (expected {JSON_SCHEMA_VERSION}, \
             as printed by 'cswap list --json')",
            pyjson::repr(version)
        )));
    }
    let Some(Value::Array(rows)) = document.get("accounts") else {
        return Err(transfer_error("usage document has no accounts list"));
    };

    let local = sw.get_sequence_data_migrated()?.unwrap_or_default();
    let now = sw.env.clock.now();
    let mut readings: BTreeMap<String, (Value, f64)> = BTreeMap::new();
    let mut identities: Identities = BTreeMap::new();
    let mut order: Vec<(String, String)> = Vec::new();
    let mut skipped = 0;
    for row in rows {
        let Value::Object(row) = row else {
            return Err(transfer_error("each account row must be a JSON object"));
        };
        let email = row.get("email").and_then(Value::as_str).unwrap_or_default();
        let org_uuid = match row.get("organizationUuid") {
            Some(v) if truthy(v) => v.as_str(),
            _ => Some(""),
        };
        let Some(org_uuid) = org_uuid.filter(|_| !email.is_empty()) else {
            return Err(transfer_error(
                "each account row needs an email and an organizationUuid",
            ));
        };
        if row.get("usageStatus").and_then(Value::as_str) != Some("ok") {
            skipped += 1;
            continue;
        }
        let age_s = match row.get("usageAgeSeconds") {
            Some(Value::Number(n)) => n.as_f64().filter(|a| a.is_finite() && *a >= 0.0),
            _ => None,
        };
        let Some(age_s) = age_s else {
            return Err(transfer_error(format!(
                "usageAgeSeconds for {email} must be a non-negative number"
            )));
        };
        let usage = usage_from_json(row.get("usage").unwrap_or(&Value::Null), now)
            .map_err(|e| transfer_error(format!("usage for {email}: {e}")))?;
        let Some(num) = Switcher::find_account_slot(&local, email, org_uuid) else {
            skipped += 1;
            continue;
        };
        if readings.contains_key(&num) {
            return Err(transfer_error(format!(
                "duplicate account in usage document: {email} (org={})",
                if org_uuid.is_empty() {
                    "personal"
                } else {
                    org_uuid
                }
            )));
        }
        readings.insert(num.clone(), (Value::Object(usage), age_s));
        identities.insert(num.clone(), (email.to_owned(), org_uuid.to_owned()));
        order.push((num, email.to_owned()));
    }

    let adopted = sw.usage_store().adopt(&readings, &identities, hold_s)?;
    for (num, email) in &order {
        if adopted.contains(num) {
            sw.console
                .err_line(&format!("Adopted usage for {email} → slot {num}"));
        } else {
            sw.console.err_line(&format!(
                "Kept slot {num}'s own reading for {email}: it is newer"
            ));
        }
    }
    let mut summary = format!(
        "Done: {} adopted, {} kept, {skipped} skipped",
        adopted.len(),
        readings.len() - adopted.len()
    );
    if let Some(hold) = hold_s
        && !readings.is_empty()
    {
        if hold > 0.0 {
            summary.push_str(&format!("; fetching held for up to {hold:.0}s"));
        } else {
            summary.push_str("; holds lifted");
        }
    }
    sw.console.err_line(&summary);
    Ok(())
}

#[cfg(test)]
mod tests;
