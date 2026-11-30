//! The passive "newer version available" hint. Ports `update_check.py`
//! (`check_for_update` and its version comparison).
//!
//! **Source.** The Python build asks PyPI (or uv) for the latest
//! `claude-swap`. This build is distributed from GitHub releases and Homebrew,
//! not PyPI, so it asks GitHub for the latest release of
//! `tyevco/claude-swap-rs` ([`RELEASES_URL`]) and reads its `tag_name`
//! (`vX.Y.Z`, the leading `v` dropped). GitHub's "latest release" skips drafts
//! and releases marked pre-release. The running version is
//! `CARGO_PKG_VERSION`, which the caller passes in. The uv-specific parts of
//! the Python module (receipt cooldowns, `uv pip list`, the held-back-release
//! notice) have no counterpart here.
//!
//! **Cache.** The answer is kept in `cache/update_check.json` in the shared
//! [`crate::cache`] format: a successful lookup for a day ([`CACHE_TTL`]), a
//! failure (cached as `null`) for an hour ([`FAILURE_TTL`]), so a dead network
//! costs one 2-second attempt per hour rather than one per command. A cached
//! value of any other shape is refetched.
//!
//! **Hint.** A Homebrew install is told to `brew upgrade <formula>`, anything
//! else to run `cswap upgrade`. Homebrew is recognised by the executable
//! resolving into a Homebrew prefix's `Cellar` (or `Caskroom`).
//!
//! **When.** [`passive_notice`] applies the CLI's skip conditions: never
//! after `--purge` (it would recreate the cache inside the directory just
//! deleted), `--upgrade` or `--json`, and never when `updates.check` is false,
//! so no request is sent at all.
//!
//! `cswap upgrade` itself lives in the CLI (`crates/cli/src/upgrade.rs`) and
//! reuses [`homebrew_formula`] and [`is_newer`].

use std::cmp::Ordering;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::cache::{cache_dir, read_cache, write_cache};
use crate::http::{self, Request};
use crate::settings::load_update_settings;
use crate::{Env, paths};

pub const CACHE_FILENAME: &str = "update_check.json";
/// A successful lookup is kept for a day.
pub const CACHE_TTL: f64 = 24.0 * 3600.0;
/// A failed one is retried after an hour.
pub const FAILURE_TTL: f64 = 3600.0;
pub const RELEASES_URL: &str = "https://api.github.com/repos/tyevco/claude-swap-rs/releases/latest";
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
/// The formula name used when the Cellar path does not name one.
const DEFAULT_FORMULA: &str = "claude-swap";

pub fn cache_path(env: &Env) -> PathBuf {
    cache_dir(env).join(CACHE_FILENAME)
}

// Versions.

const PRE_KEYWORDS: &[(&str, u8)] = &[
    ("alpha", 0),
    ("beta", 1),
    ("preview", 2),
    ("pre", 2),
    ("rc", 2),
    ("a", 0),
    ("b", 1),
    ("c", 2),
];
const FINAL_RANK: u8 = 3;

/// A version as a sort key: the release first, and only then the pre-release
/// fields, which puts 0.27.0b1 below 0.27.0 and both below 0.28.0.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Version {
    release: Vec<u64>,
    /// [`FINAL_RANK`] when this is not a pre-release.
    pre_rank: u8,
    pre_number: u64,
}

fn take_digits(s: &str) -> (&str, &str) {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    s.split_at(end)
}

fn strip_sep(s: &str) -> &str {
    s.strip_prefix(['-', '_', '.']).unwrap_or(s)
}

/// Parse a release number with an optional PEP 440 pre-release suffix, as the
/// Python regex `(\d+(?:\.\d+)*)(?:[-_.]?(alpha|beta|preview|pre|rc|a|b|c)[-_.]?(\d+)?)?`
/// does (case-insensitive, anchored at the start only, so trailing text is
/// ignored). A semver pre-release such as `0.2.0-beta.1` reads as beta 1.
/// Development and post releases are not modeled, so they collapse onto the
/// release they belong to.
fn parse_version(v: &str) -> Option<Version> {
    let (first, mut rest) = take_digits(v);
    if first.is_empty() {
        return None;
    }
    let mut release = vec![first.parse::<u64>().ok()?];
    while let Some(after_dot) = rest.strip_prefix('.') {
        let (digits, tail) = take_digits(after_dot);
        if digits.is_empty() {
            break;
        }
        release.push(digits.parse().ok()?);
        rest = tail;
    }
    // PEP 440 makes 0.27 and 0.27.0 the same release, and the pre-release rank
    // only means anything once the release segments line up.
    while release.len() > 1 && release.last() == Some(&0) {
        release.pop();
    }
    let after_sep = strip_sep(rest);
    let lower = after_sep.to_ascii_lowercase();
    let Some(&(word, pre_rank)) = PRE_KEYWORDS.iter().find(|(w, _)| lower.starts_with(w)) else {
        return Some(Version {
            release,
            pre_rank: FINAL_RANK,
            pre_number: 0,
        });
    };
    let (digits, _) = take_digits(strip_sep(&after_sep[word.len()..]));
    let pre_number = if digits.is_empty() {
        0
    } else {
        digits.parse().ok()?
    };
    Some(Version {
        release,
        pre_rank,
        pre_number,
    })
}

/// Whether `latest` is an upgrade worth telling the user about; `None` when
/// either version does not parse.
pub fn is_newer(latest: &str, current: &str) -> Option<bool> {
    let latest = parse_version(latest)?;
    let current = parse_version(current)?;
    // Nobody on a final release asked to be moved onto a pre-release, so we
    // stay quiet for them; people already running one still hear about later
    // pre-releases.
    if latest.pre_rank != FINAL_RANK && current.pre_rank == FINAL_RANK {
        return Some(false);
    }
    Some(latest.cmp(&current) == Ordering::Greater)
}

// Lookup.

/// The latest release's version (its tag without the leading `v`), or `None`
/// on any failure: a transport error, a non-200 status (404 while the repo
/// has no release), or a body without a string `tag_name`.
fn fetch_latest(env: &Env, url: &str, current_version: &str) -> Option<String> {
    let req = Request::get(url, LOOKUP_TIMEOUT)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", format!("cswap/{current_version}"));
    let resp = http::send(env, &req).ok()?;
    if resp.status != 200 {
        return None;
    }
    let body: Value = serde_json::from_slice(&resp.body.ok()?).ok()?;
    let tag = body.get("tag_name")?.as_str()?;
    let version = tag
        .strip_prefix('v')
        .or_else(|| tag.strip_prefix('V'))
        .unwrap_or(tag);
    (!version.is_empty()).then(|| version.to_owned())
}

// Install method.

/// The Homebrew formula this executable belongs to, or `None` when it is not
/// a Homebrew install.
///
/// Homebrew keeps a formula's files in `<prefix>/Cellar/<formula>/<version>/`
/// and links them into `<prefix>/bin`, so the executable, with links resolved,
/// lies under a Cellar. The prefixes looked at are `HOMEBREW_CELLAR`,
/// `HOMEBREW_PREFIX` and Homebrew's defaults (`/opt/homebrew`, `/usr/local`,
/// `/home/linuxbrew/.linuxbrew`, `~/.linuxbrew`); `Caskroom` is accepted
/// beside `Cellar` for a cask.
pub fn homebrew_formula(env: &Env, exe: &Path) -> Option<String> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(cellar) = env.var_nonempty("HOMEBREW_CELLAR") {
        roots.push(PathBuf::from(cellar));
    }
    let mut prefixes: Vec<PathBuf> = Vec::new();
    if let Some(prefix) = env.var_nonempty("HOMEBREW_PREFIX") {
        prefixes.push(PathBuf::from(prefix));
    }
    prefixes.extend(
        ["/opt/homebrew", "/usr/local", "/home/linuxbrew/.linuxbrew"]
            .iter()
            .map(PathBuf::from),
    );
    prefixes.push(env.home.join(".linuxbrew"));
    for prefix in &prefixes {
        roots.push(prefix.join("Cellar"));
        roots.push(prefix.join("Caskroom"));
    }
    let mut candidates = vec![exe.to_path_buf()];
    if let Ok(resolved) = std::fs::canonicalize(exe) {
        candidates.push(resolved);
    }
    for candidate in &candidates {
        for root in &roots {
            let mut roots_to_try = vec![root.clone()];
            if let Ok(r) = std::fs::canonicalize(root) {
                roots_to_try.push(r);
            }
            for root in roots_to_try {
                if let Ok(rel) = candidate.strip_prefix(&root) {
                    let formula = match rel.components().next() {
                        Some(Component::Normal(name)) => name.to_string_lossy().into_owned(),
                        _ => DEFAULT_FORMULA.to_owned(),
                    };
                    return Some(formula);
                }
            }
        }
    }
    None
}

/// `check_for_update` against `url` instead of GitHub, for tests.
fn check_for_update_at(
    env: &Env,
    url: &str,
    current_version: &str,
    exe: Option<&Path>,
) -> Option<String> {
    let path = cache_path(env);
    let mut cached = read_cache(env, &path, CACHE_TTL);
    if cached == Some(Value::Null) {
        // A cached failure. Keep it for an hour, not a day.
        cached = read_cache(env, &path, FAILURE_TTL);
    }
    let latest = match cached {
        Some(Value::String(s)) => Some(s),
        Some(Value::Null) => None,
        _ => {
            let latest = fetch_latest(env, url, current_version);
            // A failure is cached as null and expires after FAILURE_TTL. A
            // cache that cannot be written silences the hint, as in Python.
            let data = latest.clone().map_or(Value::Null, Value::String);
            write_cache(env, &path, &data).ok()?;
            latest
        }
    };
    let latest = latest.filter(|l| !l.is_empty())?;
    if !is_newer(&latest, current_version)? {
        return None;
    }
    let hint = match exe.and_then(|e| homebrew_formula(env, e)) {
        Some(formula) => format!("Run `brew upgrade {formula}` to update."),
        None => "Run `cswap upgrade` to update.".to_owned(),
    };
    Some(format!(
        "A newer version of claude-swap is available ({latest}). \
         You are using {current_version}. {hint}"
    ))
}

/// A notification if a newer release exists, else `None`. Never fails: any
/// error is `None`.
///
/// `current_version` is the running build's (`env!("CARGO_PKG_VERSION")`);
/// `exe` is the running executable (`std::env::current_exe()`), used only to
/// tell a Homebrew install apart.
pub fn check_for_update(env: &Env, current_version: &str, exe: Option<&Path>) -> Option<String> {
    check_for_update_at(env, RELEASES_URL, current_version, exe)
}

/// What the finished command was, for the skip conditions of [`passive_notice`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Invocation {
    pub json: bool,
    pub purge: bool,
    pub upgrade: bool,
}

/// The hint the CLI shows after a command, or `None` when it is skipped or
/// there is nothing newer. The CLI prints it muted to stderr after a blank
/// line (`"\n{muted(msg)}"`).
pub fn passive_notice(
    env: &Env,
    invocation: Invocation,
    current_version: &str,
    exe: Option<&Path>,
) -> Option<String> {
    passive_notice_at(env, RELEASES_URL, invocation, current_version, exe)
}

fn passive_notice_at(
    env: &Env,
    url: &str,
    invocation: Invocation,
    current_version: &str,
    exe: Option<&Path>,
) -> Option<String> {
    if invocation.purge || invocation.upgrade || invocation.json {
        return None;
    }
    if !load_update_settings(&paths::backup_root(env)).check {
        return None;
    }
    check_for_update_at(env, url, current_version, exe)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Platform;
    use crate::http::fake::{FakeServer, Reply};
    use crate::oauth::epoch_secs;
    use serde_json::json;

    const PATH: &str = "/repos/tyevco/claude-swap-rs/releases/latest";

    struct Fixture {
        _tmp: tempfile::TempDir,
        env: Env,
    }

    fn setup() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        Fixture { _tmp: tmp, env }
    }

    fn release_server(tag: &'static str) -> FakeServer {
        FakeServer::start(move |_| Reply::json(200, &json!({"tag_name": tag, "draft": false})))
    }

    fn url(server: &FakeServer) -> String {
        format!("{}{PATH}", server.origin)
    }

    /// A URL nothing listens on: a refused connection.
    fn dead_url() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        format!("http://127.0.0.1:{port}{PATH}")
    }

    fn write_cached(env: &Env, data: Value, age: f64) {
        let path = cache_path(env);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let ts = epoch_secs(env.clock.now()) - age;
        std::fs::write(&path, json!({"timestamp": ts, "data": data}).to_string()).unwrap();
    }

    fn cached_data(env: &Env) -> Value {
        let raw: Value =
            serde_json::from_str(&std::fs::read_to_string(cache_path(env)).unwrap()).unwrap();
        raw["data"].clone()
    }

    fn check(f: &Fixture, server: &FakeServer, current: &str) -> Option<String> {
        check_for_update_at(&f.env, &url(server), current, None)
    }

    // TestCheckForUpdate

    #[test]
    fn newer_version_available() {
        let f = setup();
        let server = release_server("v0.4.0");
        let msg = check(&f, &server, "0.3.2").unwrap();
        assert!(msg.contains("0.4.0") && msg.contains("0.3.2"), "{msg}");
        assert!(msg.contains("(0.4.0)"), "the tag's v is dropped: {msg}");
        let req = &server.requests()[0];
        assert_eq!(req.path, PATH);
        assert_eq!(req.header("Accept"), Some("application/vnd.github+json"));
        assert_eq!(req.header("User-Agent"), Some("cswap/0.3.2"));
        assert_eq!(cached_data(&f.env), json!("0.4.0"));
    }

    #[test]
    fn already_on_latest() {
        let f = setup();
        let server = release_server("v0.3.2");
        assert_eq!(check(&f, &server, "0.3.2"), None);
    }

    #[test]
    fn network_error_returns_none_and_caches() {
        let f = setup();
        assert_eq!(
            check_for_update_at(&f.env, &dead_url(), "0.3.2", None),
            None
        );
        assert_eq!(cached_data(&f.env), Value::Null);
    }

    #[test]
    fn error_status_and_bad_body_are_cached_failures() {
        for reply in [
            Reply::json(404, &json!({"message": "Not Found"})),
            Reply::raw(200, b"not json"),
            Reply::json(200, &json!({"name": "no tag"})),
        ] {
            let f = setup();
            let server = FakeServer::start(move |_| reply.clone());
            assert_eq!(check(&f, &server, "0.3.2"), None);
            assert_eq!(cached_data(&f.env), Value::Null);
        }
    }

    #[test]
    fn fresh_error_cache_skips_network() {
        let f = setup();
        write_cached(&f.env, Value::Null, 0.0);
        let server = release_server("v0.4.0");
        assert_eq!(check(&f, &server, "0.3.2"), None);
        assert!(server.requests().is_empty());
    }

    #[test]
    fn failed_lookup_is_retried_after_an_hour() {
        // A cached failure outlives a flaky moment, not a working day.
        let f = setup();
        write_cached(&f.env, Value::Null, FAILURE_TTL + 1.0);
        let server = release_server("v0.4.0");
        let msg = check(&f, &server, "0.3.2").unwrap();
        assert_eq!(server.requests().len(), 1);
        assert!(msg.contains("0.4.0"));
    }

    #[test]
    fn successful_lookup_outlives_the_failure_backoff() {
        let f = setup();
        write_cached(&f.env, json!("0.4.0"), FAILURE_TTL + 1.0);
        let server = release_server("v0.9.0");
        let msg = check(&f, &server, "0.3.2").unwrap();
        assert!(server.requests().is_empty());
        assert!(msg.contains("0.4.0"));
    }

    #[test]
    fn fresh_cache_no_network() {
        let f = setup();
        write_cached(&f.env, json!("0.5.0"), 0.0);
        let server = release_server("v0.9.0");
        let msg = check(&f, &server, "0.3.2").unwrap();
        assert!(server.requests().is_empty());
        assert!(msg.contains("0.5.0"));
    }

    #[test]
    fn stale_cache_fetches() {
        let f = setup();
        write_cached(&f.env, json!("0.3.0"), CACHE_TTL + 1.0);
        let server = release_server("v0.4.0");
        let msg = check(&f, &server, "0.3.2").unwrap();
        assert_eq!(server.requests().len(), 1);
        assert!(msg.contains("0.4.0"));
    }

    #[test]
    fn cache_in_an_unknown_shape_is_refetched() {
        let f = setup();
        write_cached(&f.env, json!({"latest": "0.28.0"}), 0.0);
        let server = release_server("v0.28.0");
        assert!(check(&f, &server, "0.27.2").is_some());
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn written_cache_is_readable_by_the_shared_format() {
        let f = setup();
        let server = release_server("v0.4.0");
        check(&f, &server, "0.3.2");
        assert_eq!(
            read_cache(&f.env, &cache_path(&f.env), CACHE_TTL),
            Some(json!("0.4.0"))
        );
        assert!(cache_path(&f.env).ends_with("cache/update_check.json"));
    }

    // TestCheckForUpdatePrereleases

    #[test]
    fn prerelease_is_told_about_later_release() {
        let f = setup();
        let server = release_server("v0.28.0");
        let msg = check(&f, &server, "0.27.0b1").unwrap();
        assert!(msg.contains("0.28.0") && msg.contains("0.27.0b1"));
    }

    #[test]
    fn prerelease_is_told_about_its_own_final_release() {
        let f = setup();
        let server = release_server("v0.27.0");
        assert!(check(&f, &server, "0.27.0b1").unwrap().contains("0.27.0"));
        let f = setup();
        assert!(check(&f, &server, "0.27.0-beta.1").is_some());
    }

    #[test]
    fn prerelease_is_told_about_later_prerelease() {
        let f = setup();
        let server = release_server("v0.27.0rc1");
        assert!(
            check(&f, &server, "0.27.0b2")
                .unwrap()
                .contains("0.27.0rc1")
        );
    }

    #[test]
    fn final_release_is_not_pushed_onto_a_prerelease() {
        let f = setup();
        let server = release_server("v0.28.0-beta.1");
        assert_eq!(check(&f, &server, "0.27.0"), None);
    }

    #[test]
    fn unparseable_version_stays_silent() {
        let f = setup();
        let server = release_server("v0.28.0");
        assert_eq!(check(&f, &server, "main"), None);
        let f = setup();
        let server = release_server("nightly");
        assert_eq!(check(&f, &server, "0.27.0"), None);
    }

    #[test]
    fn version_parsing_matches_the_python_regex() {
        let v = |s| parse_version(s).unwrap();
        assert_eq!(v("0.27"), v("0.27.0"));
        assert_eq!(v("1.0.0").release, vec![1]);
        assert_eq!((v("0.27.0b1").pre_rank, v("0.27.0b1").pre_number), (1, 1));
        assert_eq!(
            (v("0.2.0-beta.3").pre_rank, v("0.2.0-beta.3").pre_number),
            (1, 3)
        );
        assert_eq!((v("1.0RC2").pre_rank, v("1.0RC2").pre_number), (2, 2));
        assert_eq!((v("1.0pre").pre_rank, v("1.0pre").pre_number), (2, 0));
        assert_eq!(
            (v("1.0_alpha_4").pre_rank, v("1.0_alpha_4").pre_number),
            (0, 4)
        );
        assert_eq!(v("1.0.dev3").pre_rank, FINAL_RANK);
        assert_eq!(v("1.0.post1"), v("1.0"));
        assert_eq!(v("1.2.3+local").release, vec![1, 2, 3]);
        assert!(parse_version("v1.0").is_none());
        assert!(parse_version("").is_none());
        assert!(v("0.27.0b1") < v("0.27.0"));
        assert!(v("0.27.0") < v("0.28.0b1"));
        assert!(v("0.27.0rc1") > v("0.27.0b2"));
        assert!(v("0.10.0") > v("0.9.9"));
    }

    // TestCheckForUpdateMessage

    #[test]
    fn plain_install_suggests_cswap_upgrade() {
        let f = setup();
        let server = release_server("v0.4.0");
        let exe = f.env.home.join(".cargo/bin/cswap");
        let msg = check_for_update_at(&f.env, &url(&server), "0.3.2", Some(&exe)).unwrap();
        assert_eq!(
            msg,
            "A newer version of claude-swap is available (0.4.0). \
             You are using 0.3.2. Run `cswap upgrade` to update."
        );
    }

    #[test]
    fn homebrew_install_suggests_brew_upgrade() {
        let f = setup();
        let server = release_server("v0.4.0");
        let prefix = f.env.home.join("brew");
        let env = f
            .env
            .clone()
            .with_var("HOMEBREW_PREFIX", prefix.as_os_str());
        let exe = prefix.join("Cellar/cswap/0.3.2/bin/cswap");
        let msg = check_for_update_at(&env, &url(&server), "0.3.2", Some(&exe)).unwrap();
        assert!(
            msg.ends_with("Run `brew upgrade cswap` to update."),
            "{msg}"
        );
        assert!(!msg.contains("cswap upgrade`"));
    }

    #[test]
    fn homebrew_detection() {
        let f = setup();
        let env = &f.env;
        assert_eq!(
            homebrew_formula(
                env,
                Path::new("/opt/homebrew/Cellar/claude-swap/1.0/bin/cswap")
            ),
            Some("claude-swap".into())
        );
        assert_eq!(
            homebrew_formula(
                env,
                Path::new("/home/linuxbrew/.linuxbrew/Cellar/cswap/1.0/bin/cswap")
            ),
            Some("cswap".into())
        );
        // A bin directory beside a Cellar is not inside it.
        assert_eq!(
            homebrew_formula(env, Path::new("/usr/local/bin/cswap-not-installed")),
            None
        );
        assert_eq!(
            homebrew_formula(env, Path::new("/home/me/.cargo/bin/cswap")),
            None
        );
        let cellar = f.env.home.join("cellar");
        let env = f
            .env
            .clone()
            .with_var("HOMEBREW_CELLAR", cellar.as_os_str());
        assert_eq!(
            homebrew_formula(&env, &cellar.join("x/1/bin/cswap")),
            Some("x".into())
        );
    }

    #[cfg(unix)]
    #[test]
    fn homebrew_link_is_resolved() {
        // `<prefix>/bin/cswap` is a link into the Cellar.
        let f = setup();
        let prefix = f.env.home.join("brew");
        let real = prefix.join("Cellar/cswap/1.0/bin/cswap");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&real, "").unwrap();
        std::fs::create_dir_all(prefix.join("bin")).unwrap();
        let link = prefix.join("bin/cswap");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let env = f
            .env
            .clone()
            .with_var("HOMEBREW_PREFIX", prefix.as_os_str());
        assert_eq!(homebrew_formula(&env, &link), Some("cswap".into()));
    }

    // Skip conditions (cli.main).

    #[test]
    fn passive_notice_skips() {
        let server = release_server("v0.4.0");
        for inv in [
            Invocation {
                json: true,
                ..Default::default()
            },
            Invocation {
                purge: true,
                ..Default::default()
            },
            Invocation {
                upgrade: true,
                ..Default::default()
            },
        ] {
            let f = setup();
            assert_eq!(
                passive_notice_at(&f.env, &url(&server), inv, "0.3.2", None),
                None
            );
            assert!(!cache_path(&f.env).exists(), "{inv:?}");
        }
        assert!(server.requests().is_empty());
    }

    #[test]
    fn passive_notice_respects_the_setting() {
        let server = release_server("v0.4.0");
        let f = setup();
        let root = paths::backup_root(&f.env);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("settings.json"),
            r#"{"updates": {"check": false}}"#,
        )
        .unwrap();
        let inv = Invocation::default();
        assert_eq!(
            passive_notice_at(&f.env, &url(&server), inv, "0.3.2", None),
            None
        );
        assert!(server.requests().is_empty());

        std::fs::write(
            root.join("settings.json"),
            r#"{"updates": {"check": true}}"#,
        )
        .unwrap();
        assert!(passive_notice_at(&f.env, &url(&server), inv, "0.3.2", None).is_some());
        assert_eq!(server.requests().len(), 1);
    }
}
