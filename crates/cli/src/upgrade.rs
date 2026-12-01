//! `cswap upgrade` (alias `update`): replace this install with the latest
//! release. Ports `update_check.run_self_upgrade` to how this build is
//! distributed: GitHub releases and Homebrew instead of PyPI via uv or pipx.
//!
//! **Homebrew.** An executable that resolves into a Homebrew Cellar
//! ([`update_check::homebrew_formula`]) belongs to Homebrew, which must do the
//! replacing or its records go stale. `brew upgrade <formula>` is run (found
//! on the `Env`'s `PATH`) and its exit code returned; without `brew` on `PATH`
//! the command is printed for the user to run.
//!
//! **Anything else.** The latest release is looked up through the GitHub API
//! ([`update_check::RELEASES_URL`]). Nothing is downloaded when it is not newer
//! than the running build ([`update_check::is_newer`], so a final release is
//! never moved onto a pre-release). Otherwise the bare binary built for this
//! target (`cswap-<target>`, `.exe` on Windows; see [`release_target`]) and the
//! release's `SHA256SUMS` are downloaded, the binary's SHA-256 is checked
//! against its line in the sums, and only then is anything written.
//!
//! **Replacing.** The running executable is replaced by temp file and rename
//! in its own directory ([`fsutil::atomic_write_bytes`], mode 0755), through a
//! symlink to the file it names, so a reader sees the old binary or the new
//! one, never part of one. A rename gives the new binary a new inode, which
//! macOS needs: overwriting a signed Mach-O in place leaves the kernel's cached
//! signature stale and the next launch is killed. The `cswap` and
//! `claude-swap` binaries are the same program (they differ only in the name
//! shown), so when the other name sits beside the running one it is replaced
//! with the same bytes and the two stay one version. An alias that is not
//! installed is not created.
//!
//! Windows will not replace a running `.exe`, but it will rename one, so each
//! target is first moved aside to `<name>.old` and moved back if the write
//! fails. The `.old` files are removed at the next upgrade, once the process
//! that held them has exited.
//!
//! **Packaged copies** ([`packaged_install`]) are never replaced in place. The
//! `cswap` inside the tray app (its macOS bundle or Windows install folder)
//! is updated by the app, which updates itself; one in `/usr/bin` belongs to a
//! `.deb` or `.rpm` and its package manager.
//!
//! **The background service.** After a successful upgrade (either route) an
//! installed `cswap service` is handed to
//! [`cswap_core::service::Service::after_upgrade`]: re-pointed when the
//! executable it pins is gone or is another, and restarted onto the new build
//! when it runs. A failure there is a warning; the upgrade itself stands.

use std::path::{Path, PathBuf};
use std::time::Duration;

use cswap_core::fsutil::{self, WriteOptions};
use cswap_core::http::{self, Request};
use cswap_core::{Env, update_check};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::commands::Run;
use crate::{CommandError, VERSION};

/// The name of the checksum file published with every release.
pub const SUMS_ASSET: &str = "SHA256SUMS";
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
/// The largest binary accepted. A release build is about 6 MiB.
const MAX_BINARY_BYTES: u64 = 128 * 1024 * 1024;
/// The two names the program is installed under.
const NAMES: [&str; 2] = ["cswap", "claude-swap"];

/// The release target this build was compiled for, as the release workflow
/// names its assets; `None` where no release binary is published. Linux
/// releases are static musl builds, so a glibc build upgrades onto one.
pub const fn release_target() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("aarch64-apple-darwin")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("x86_64-apple-darwin")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("x86_64-unknown-linux-musl")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("aarch64-unknown-linux-musl")
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some("x86_64-pc-windows-msvc")
    } else {
        None
    }
}

/// The bare-binary asset for `target`.
pub fn binary_asset(target: &str) -> String {
    if target.contains("windows") {
        format!("cswap-{target}.exe")
    } else {
        format!("cswap-{target}")
    }
}

/// What one upgrade runs against; tests point it at a fake server.
pub(crate) struct Source<'a> {
    pub releases_url: &'a str,
    pub current_version: &'a str,
    pub target: Option<&'a str>,
}

/// The `upgrade` command.
pub(crate) fn run(run: &Run) -> Result<u8, CommandError> {
    upgrade(
        run,
        &Source {
            releases_url: update_check::RELEASES_URL,
            current_version: VERSION,
            target: release_target(),
        },
    )
}

/// Who installed a `cswap` that `cswap upgrade` must not replace in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Packaged {
    /// The tray app's bundle (macOS) or install folder (Windows): the app
    /// updates itself, and this copy with it.
    App,
    /// A `.deb` or `.rpm` in `/usr/bin`, which only the package manager writes.
    SystemPackage,
}

/// Whether `exe` was installed by the tray app or a system package, which own
/// the file: replacing it in place either fails (`/usr/bin`) or is undone by
/// the next install.
pub(crate) fn packaged_install(env: &cswap_core::Env, exe: &Path) -> Option<Packaged> {
    let text = exe.to_string_lossy();
    if text.contains(".app/Contents/MacOS/") {
        return Some(Packaged::App);
    }
    let parent = exe.parent()?;
    if parent == Path::new("/usr/bin") {
        return Some(Packaged::SystemPackage);
    }
    for var in ["LOCALAPPDATA", "ProgramFiles"] {
        if let Some(dir) = env.var_nonempty(var)
            && parent == Path::new(dir).join("cswap")
        {
            return Some(Packaged::App);
        }
    }
    None
}

pub(crate) fn upgrade(run: &Run, source: &Source) -> Result<u8, CommandError> {
    let env = &run.ctx.env;
    let p = run.p();
    let fail = |msg: &str| {
        run.console.err_line(&p.reddened(msg));
        Ok(1)
    };
    let Some(exe) = run.ctx.exe.as_deref() else {
        return fail("Could not find the running executable, so it cannot be replaced.");
    };

    match packaged_install(env, exe) {
        Some(Packaged::App) => {
            return fail(
                "This cswap came with the cswap app, which updates itself and this copy with it: \
                 open the app's Settings and choose Check for updates.",
            );
        }
        Some(Packaged::SystemPackage) => {
            return fail(&format!(
                "This cswap came with a system package (.deb or .rpm), which only your package \
                 manager replaces. To upgrade, install the newer package instead:\n  {}",
                crate::app::TRAY_DOWNLOAD
            ));
        }
        None => {}
    }

    if let Some(formula) = update_check::homebrew_formula(env, exe) {
        let code = brew_upgrade(run, &formula);
        if code == 0 {
            refresh_service(run, exe);
        }
        return Ok(code);
    }

    let Some(target) = source.target else {
        return fail(
            "No prebuilt release exists for this platform. To upgrade, build from source:\n  \
             cargo install --git https://github.com/tyevco/claude-swap-rs cswap",
        );
    };
    let release = match fetch_release(env, source) {
        Ok(release) => release,
        Err(msg) => return fail(&msg),
    };
    let current = source.current_version;
    match update_check::is_newer(&release.version, current) {
        Some(false) => {
            run.console
                .line(&format!("claude-swap is already up to date ({current})."));
            return Ok(0);
        }
        Some(true) => {}
        None => {
            return fail(&format!(
                "Cannot compare the latest release ({}) with this build ({current}).",
                release.version
            ));
        }
    }

    let asset = binary_asset(target);
    let (Some(binary_url), Some(sums_url)) =
        (release.asset_url(&asset), release.asset_url(SUMS_ASSET))
    else {
        return fail(&format!(
            "Release {} has no {asset} with a {SUMS_ASSET}; nothing was changed.",
            release.tag
        ));
    };
    run.console
        .line(&format!("Downloading claude-swap {}...", release.version));
    let sums = match download(env, sums_url, LOOKUP_TIMEOUT, 1024 * 1024, current) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(msg) => return fail(&msg),
    };
    let Some(expected) = expected_sum(&sums, &asset) else {
        return fail(&format!(
            "{SUMS_ASSET} has no entry for {asset}; nothing was changed."
        ));
    };
    let binary = match download(env, binary_url, DOWNLOAD_TIMEOUT, MAX_BINARY_BYTES, current) {
        Ok(bytes) => bytes,
        Err(msg) => return fail(&msg),
    };
    let actual = hex(&Sha256::digest(&binary));
    if actual != expected {
        return fail(&format!(
            "The downloaded {asset} does not match its SHA-256 in {SUMS_ASSET}; nothing was changed."
        ));
    }

    for target in install_targets(exe) {
        if let Err(err) = replace(env, &target, &binary) {
            return fail(&format!("Could not replace {}: {err}", target.display()));
        }
    }
    run.console.line(&p.accent(&format!(
        "claude-swap upgraded: {current} -> {}",
        release.version
    )));
    refresh_service(run, exe);
    Ok(0)
}

/// Re-point or restart an installed background service onto the new build.
/// `exe` is this process's executable; after `brew upgrade` its Cellar path
/// is gone, so the same name on `PATH` stands in for it.
fn refresh_service(run: &Run, exe: &Path) {
    let env = &run.ctx.env;
    let Ok(svc) = cswap_core::service::Service::new(env, run.ctx.service_runner.as_ref()) else {
        return;
    };
    let current = if exe.exists() {
        exe.to_path_buf()
    } else {
        let name = exe
            .file_stem()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "cswap".into());
        find_on_path(env, &name).unwrap_or_else(|| exe.to_path_buf())
    };
    match svc.after_upgrade(&current) {
        Ok(Some(msg)) => run.console.line(&msg),
        Ok(None) => {}
        Err(e) => run.console.err_line(&run.p().yellowed(&format!(
            "The background service could not be restarted onto the new build ({e}). Run \
             `cswap service install`."
        ))),
    }
}

/// Run `brew upgrade <formula>`; print it instead when `brew` is not on PATH.
fn brew_upgrade(run: &Run, formula: &str) -> u8 {
    let env = &run.ctx.env;
    let command = format!("brew upgrade {formula}");
    let Some(brew) = find_on_path(env, "brew") else {
        run.console.err_line(&run.p().reddened(&format!(
            "claude-swap was installed with Homebrew, but `brew` is not on PATH. Run:\n  {command}"
        )));
        return 1;
    };
    run.console
        .line(&format!("Running {}", run.p().accent(&command)));
    let status = std::process::Command::new(brew)
        .args(["upgrade", formula])
        .env_clear()
        .envs(env.vars())
        .current_dir(&run.ctx.cwd)
        .status();
    match status {
        Ok(status) => status.code().map_or(1, |c| u8::try_from(c).unwrap_or(1)),
        Err(err) => {
            run.console
                .err_line(&run.p().reddened(&format!("Could not run brew: {err}")));
            1
        }
    }
}

/// `program` in a directory of the `Env`'s `PATH`.
fn find_on_path(env: &Env, program: &str) -> Option<PathBuf> {
    let path = env.var_nonempty("PATH")?;
    std::env::split_paths(path)
        .flat_map(|dir| {
            let plain = dir.join(program);
            let exe = dir.join(format!("{program}.exe"));
            [plain, exe]
        })
        .find(|candidate| candidate.is_file())
}

struct Release {
    tag: String,
    version: String,
    /// `(name, browser_download_url)` per asset.
    assets: Vec<(String, String)>,
}

impl Release {
    fn asset_url(&self, name: &str) -> Option<&str> {
        self.assets
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, url)| url.as_str())
    }
}

fn fetch_release(env: &Env, source: &Source) -> Result<Release, String> {
    let req = Request::get(source.releases_url, LOOKUP_TIMEOUT)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", format!("cswap/{}", source.current_version));
    let failed = |why: String| format!("Could not look up the latest release: {why}.");
    let resp = http::send(env, &req).map_err(|e| failed(e.name))?;
    if resp.status != 200 {
        return Err(failed(format!("HTTP {}", resp.status)));
    }
    let body = resp.body.map_err(|e| failed(e.name))?;
    let json: Value =
        serde_json::from_slice(&body).map_err(|_| failed("the reply is not JSON".into()))?;
    let tag = json
        .get("tag_name")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| failed("the reply names no release".into()))?;
    let version = tag
        .strip_prefix('v')
        .or_else(|| tag.strip_prefix('V'))
        .unwrap_or(tag);
    let assets = json
        .get("assets")
        .and_then(Value::as_array)
        .map(|assets| {
            assets
                .iter()
                .filter_map(|a| {
                    let name = a.get("name")?.as_str()?;
                    let url = a.get("browser_download_url")?.as_str()?;
                    Some((name.to_owned(), url.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Release {
        tag: tag.to_owned(),
        version: version.to_owned(),
        assets,
    })
}

fn download(
    env: &Env,
    url: &str,
    timeout: Duration,
    limit: u64,
    current_version: &str,
) -> Result<Vec<u8>, String> {
    let req = Request::get(url, timeout)
        .header("Accept", "application/octet-stream")
        .header("User-Agent", format!("cswap/{current_version}"))
        .max_body(limit);
    let failed = |why: &str| format!("Could not download {url}: {why}; nothing was changed.");
    let resp = http::send(env, &req).map_err(|e| failed(&e.name))?;
    if resp.status != 200 {
        return Err(failed(&format!("HTTP {}", resp.status)));
    }
    resp.body.map_err(|e| failed(&e.name))
}

/// The lowercase hex SHA-256 listed for `name` in a `sha256sum`-format file
/// (`<hex>  <name>`, or `<hex> *<name>` for binary mode).
pub fn expected_sum(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, file) = line.trim().split_once(char::is_whitespace)?;
        let file = file.trim_start();
        let file = file.strip_prefix('*').unwrap_or(file);
        let valid = hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit());
        (file == name && valid).then(|| hash.to_ascii_lowercase())
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The running executable, then the other name beside it when installed.
fn install_targets(exe: &Path) -> Vec<PathBuf> {
    let mut targets = vec![exe.to_path_buf()];
    let name = exe
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if ext.eq_ignore_ascii_case("exe") => {
            (stem.to_owned(), format!(".{ext}"))
        }
        _ => (name.clone(), String::new()),
    };
    if let Some(other) = NAMES
        .iter()
        .find(|n| **n != stem && NAMES.contains(&stem.as_str()))
    {
        let sibling = exe.with_file_name(format!("{other}{ext}"));
        if sibling.is_file() {
            targets.push(sibling);
        }
    }
    // Two names linked to one file are written once.
    let mut seen = Vec::new();
    targets.retain(|t| {
        let resolved = fsutil::publish_target(t).unwrap_or_else(|_| t.clone());
        if seen.contains(&resolved) {
            false
        } else {
            seen.push(resolved);
            true
        }
    });
    targets
}

/// Publish `binary` at `path` (through a symlink), executable.
fn replace(env: &Env, path: &Path, binary: &[u8]) -> cswap_core::Result<()> {
    let opts = WriteOptions {
        mode: 0o755,
        follow_symlinks: true,
    };
    if !cfg!(windows) {
        return fsutil::atomic_write_bytes(env, path, binary, opts);
    }
    let target = fsutil::publish_target(path)?;
    env.check_write(&target)?;
    let mut aside = target.clone().into_os_string();
    aside.push(".old");
    let aside = PathBuf::from(aside);
    // Left by the previous upgrade; still locked if that process is running.
    let _ = std::fs::remove_file(&aside);
    fsutil::replace_with_retry(&target, &aside)?;
    let written = fsutil::atomic_write_bytes(env, &target, binary, opts);
    if written.is_err() {
        let _ = fsutil::replace_with_retry(&aside, &target);
    } else {
        // Succeeds when the old binary is not the one running.
        let _ = std::fs::remove_file(&aside);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Context;
    use crate::parse::Command;
    use cswap_core::Platform;
    use cswap_core::printer::Printer;
    use cswap_core::switcher::Console;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    const TARGET: &str = "x86_64-unknown-linux-musl";
    const NEW_BINARY: &[u8] = b"#!new cswap build\n";

    /// A loopback release server: `GET path` answers from `routes`.
    struct FakeReleases {
        origin: String,
        paths: Arc<Mutex<Vec<String>>>,
    }

    impl FakeReleases {
        fn paths(&self) -> Vec<String> {
            self.paths.lock().unwrap().clone()
        }
    }

    fn sha(bytes: &[u8]) -> String {
        hex(&Sha256::digest(bytes))
    }

    /// A release `tag` whose binary is `binary` and whose sums list `listed`.
    fn release(tag: &str, binary: &[u8], listed: &str) -> FakeReleases {
        let asset = binary_asset(TARGET);
        let sums = format!(
            "{listed}  {asset}\n{}  cswap-aarch64-apple-darwin\n",
            sha(b"other")
        );
        start_with(|origin: &str| {
            let meta = json!({
                "tag_name": tag,
                "assets": [
                    {"name": asset, "browser_download_url": format!("{origin}/dl/{asset}")},
                    {"name": SUMS_ASSET, "browser_download_url": format!("{origin}/dl/{SUMS_ASSET}")},
                ],
            });
            vec![
                (
                    "/releases/latest".to_owned(),
                    200,
                    serde_json::to_vec(&meta).unwrap(),
                ),
                (format!("/dl/{asset}"), 200, binary.to_vec()),
                (format!("/dl/{SUMS_ASSET}"), 200, sums.clone().into_bytes()),
            ]
        })
    }

    /// Start a server whose routes depend on its own origin.
    fn start_with(routes: impl Fn(&str) -> Vec<(String, u16, Vec<u8>)>) -> FakeReleases {
        // Bind first so the routes can name the origin.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let routes = routes(&origin);
        let paths = Arc::new(Mutex::new(Vec::new()));
        let seen = paths.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h.trim().is_empty() {
                        break;
                    }
                }
                seen.lock().unwrap().push(path.clone());
                let (status, body) = routes
                    .iter()
                    .find(|(p, _, _)| *p == path)
                    .map(|(_, s, b)| (*s, b.clone()))
                    .unwrap_or((404, b"{}".to_vec()));
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        FakeReleases { origin, paths }
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        env: Env,
        bin: PathBuf,
    }

    fn setup() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        let bin = env.home.join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        Fixture {
            _tmp: tmp,
            env,
            bin,
        }
    }

    struct Out {
        code: u8,
        out: String,
        err: String,
    }

    fn upgrade_with(env: &Env, exe: &Path, url: &str, target: Option<&str>) -> Out {
        let (console, out, err) = Console::captured(Printer::default());
        let mut ctx = Context::new(env.clone(), console.clone(), "cswap");
        ctx.exe = Some(exe.to_path_buf());
        let run = Run {
            ctx: &ctx,
            console: &console,
            command: &Command::Upgrade,
            debug: false,
        };
        let code = upgrade(
            &run,
            &Source {
                releases_url: url,
                current_version: "0.1.0",
                target,
            },
        )
        .unwrap();
        Out {
            code,
            out: out.take(),
            err: err.take(),
        }
    }

    fn latest(server: &FakeReleases) -> String {
        format!("{}/releases/latest", server.origin)
    }

    #[test]
    fn replaces_the_executable_and_its_alias() {
        let f = setup();
        let exe = f.bin.join("cswap");
        let alias = f.bin.join("claude-swap");
        std::fs::write(&exe, b"old").unwrap();
        std::fs::write(&alias, b"old").unwrap();
        let server = release("v0.2.0", NEW_BINARY, &sha(NEW_BINARY));
        let out = upgrade_with(&f.env, &exe, &latest(&server), Some(TARGET));
        assert_eq!(out.code, 0, "{}", out.err);
        assert!(
            out.out.contains("claude-swap upgraded: 0.1.0 -> 0.2.0"),
            "{}",
            out.out
        );
        assert_eq!(std::fs::read(&exe).unwrap(), NEW_BINARY);
        assert_eq!(std::fs::read(&alias).unwrap(), NEW_BINARY);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&exe).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
        let asset = binary_asset(TARGET);
        assert_eq!(
            server.paths(),
            vec![
                "/releases/latest".to_owned(),
                format!("/dl/{SUMS_ASSET}"),
                format!("/dl/{asset}"),
            ]
        );
        // Only the published binary and its alias are left in the directory.
        let mut names: Vec<_> = std::fs::read_dir(&f.bin)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["claude-swap", "cswap"]);
    }

    #[test]
    fn an_alias_that_is_not_installed_is_not_created() {
        let f = setup();
        let exe = f.bin.join("claude-swap");
        std::fs::write(&exe, b"old").unwrap();
        let server = release("v0.2.0", NEW_BINARY, &sha(NEW_BINARY));
        let out = upgrade_with(&f.env, &exe, &latest(&server), Some(TARGET));
        assert_eq!(out.code, 0, "{}", out.err);
        assert_eq!(std::fs::read(&exe).unwrap(), NEW_BINARY);
        assert!(!f.bin.join("cswap").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_executable_is_written_through() {
        let f = setup();
        let real_dir = f.env.home.join("opt/cswap");
        std::fs::create_dir_all(&real_dir).unwrap();
        let real = real_dir.join("cswap");
        std::fs::write(&real, b"old").unwrap();
        let link = f.bin.join("cswap");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let server = release("v0.2.0", NEW_BINARY, &sha(NEW_BINARY));
        let out = upgrade_with(&f.env, &link, &latest(&server), Some(TARGET));
        assert_eq!(out.code, 0, "{}", out.err);
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&real).unwrap(), NEW_BINARY);
    }

    #[test]
    fn a_checksum_mismatch_changes_nothing() {
        let f = setup();
        let exe = f.bin.join("cswap");
        std::fs::write(&exe, b"old").unwrap();
        let server = release("v0.2.0", NEW_BINARY, &sha(b"something else"));
        let out = upgrade_with(&f.env, &exe, &latest(&server), Some(TARGET));
        assert_eq!(out.code, 1);
        assert!(
            out.err.contains("does not match its SHA-256"),
            "{}",
            out.err
        );
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
    }

    #[test]
    fn a_target_missing_from_the_sums_changes_nothing() {
        let f = setup();
        let exe = f.bin.join("cswap");
        std::fs::write(&exe, b"old").unwrap();
        let asset = binary_asset(TARGET);
        let server = start_with(|origin| {
            let meta = json!({"tag_name": "v0.2.0", "assets": [
                {"name": asset, "browser_download_url": format!("{origin}/dl/bin")},
                {"name": SUMS_ASSET, "browser_download_url": format!("{origin}/dl/sums")},
            ]});
            vec![
                (
                    "/releases/latest".into(),
                    200,
                    serde_json::to_vec(&meta).unwrap(),
                ),
                ("/dl/sums".into(), 200, b"not a sums file\n".to_vec()),
            ]
        });
        let out = upgrade_with(&f.env, &exe, &latest(&server), Some(TARGET));
        assert_eq!(out.code, 1);
        assert!(out.err.contains("has no entry for"), "{}", out.err);
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
        assert!(!server.paths().contains(&"/dl/bin".to_owned()));
    }

    #[test]
    fn a_release_without_this_target_changes_nothing() {
        let f = setup();
        let exe = f.bin.join("cswap");
        std::fs::write(&exe, b"old").unwrap();
        let server = release("v0.2.0", NEW_BINARY, &sha(NEW_BINARY));
        let out = upgrade_with(
            &f.env,
            &exe,
            &latest(&server),
            Some("riscv64gc-unknown-linux-musl"),
        );
        assert_eq!(out.code, 1);
        assert!(
            out.err
                .contains("has no cswap-riscv64gc-unknown-linux-musl"),
            "{}",
            out.err
        );
        assert_eq!(server.paths(), ["/releases/latest"]);
    }

    #[test]
    fn a_platform_without_releases_is_told_to_build_from_source() {
        let f = setup();
        let exe = f.bin.join("cswap");
        let server = release("v0.2.0", NEW_BINARY, &sha(NEW_BINARY));
        let out = upgrade_with(&f.env, &exe, &latest(&server), None);
        assert_eq!(out.code, 1);
        assert!(out.err.contains("cargo install --git"), "{}", out.err);
        assert!(server.paths().is_empty());
    }

    #[test]
    fn already_up_to_date_downloads_nothing() {
        let f = setup();
        let exe = f.bin.join("cswap");
        std::fs::write(&exe, b"old").unwrap();
        for tag in ["v0.1.0", "v0.0.9", "v0.2.0-beta.1"] {
            let server = release(tag, NEW_BINARY, &sha(NEW_BINARY));
            let out = upgrade_with(&f.env, &exe, &latest(&server), Some(TARGET));
            assert_eq!(out.code, 0, "{tag}");
            assert!(
                out.out.contains("already up to date (0.1.0)"),
                "{}",
                out.out
            );
            assert_eq!(server.paths(), ["/releases/latest"], "{tag}");
            assert_eq!(std::fs::read(&exe).unwrap(), b"old");
        }
    }

    #[test]
    fn a_failed_lookup_changes_nothing() {
        let f = setup();
        let exe = f.bin.join("cswap");
        std::fs::write(&exe, b"old").unwrap();
        let server = start_with(|_| vec![]);
        let out = upgrade_with(&f.env, &exe, &latest(&server), Some(TARGET));
        assert_eq!(out.code, 1);
        assert!(out.err.contains("HTTP 404"), "{}", out.err);
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
    }

    #[test]
    fn a_sandboxed_env_never_reaches_github() {
        let f = setup();
        let exe = f.bin.join("cswap");
        std::fs::write(&exe, b"old").unwrap();
        let out = upgrade_with(&f.env, &exe, update_check::RELEASES_URL, Some(TARGET));
        assert_eq!(out.code, 1);
        assert!(out.err.contains("NonLoopbackRefused"), "{}", out.err);
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
    }

    #[test]
    fn a_packaged_install_is_not_replaced_in_place() {
        let f = setup();
        let server = release("v0.2.0", NEW_BINARY, &sha(NEW_BINARY));
        let local = f.env.home.join("AppData/Local");
        let env = f.env.clone().with_var("LOCALAPPDATA", local.as_os_str());
        for exe in [
            f.env
                .home
                .join("Applications/cswap.app/Contents/MacOS/cswap"),
            local.join("cswap").join("cswap.exe"),
        ] {
            let out = upgrade_with(&env, &exe, &latest(&server), Some(TARGET));
            assert_eq!(out.code, 1, "{}", exe.display());
            assert!(out.err.contains("Check for updates"), "{}", out.err);
        }
        assert!(server.paths().is_empty(), "nothing is downloaded");
        assert_eq!(
            packaged_install(&env, Path::new("/usr/bin/cswap")),
            Some(Packaged::SystemPackage)
        );
        assert!(packaged_install(&env, &f.bin.join("cswap")).is_none());
    }

    #[test]
    fn homebrew_install_without_brew_prints_the_command() {
        let f = setup();
        let prefix = f.env.home.join("brew");
        let env = f
            .env
            .clone()
            .with_var("HOMEBREW_PREFIX", prefix.as_os_str())
            .with_var("PATH", f.env.home.join("empty").as_os_str());
        let exe = prefix.join("Cellar/claude-swap/0.1.0/bin/cswap");
        let server = release("v0.2.0", NEW_BINARY, &sha(NEW_BINARY));
        let out = upgrade_with(&env, &exe, &latest(&server), Some(TARGET));
        assert_eq!(out.code, 1);
        assert!(out.err.contains("brew upgrade claude-swap"), "{}", out.err);
        assert!(server.paths().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn homebrew_install_runs_brew_upgrade() {
        use std::os::unix::fs::PermissionsExt;
        let f = setup();
        let prefix = f.env.home.join("brew");
        let tools = f.env.home.join("tools");
        std::fs::create_dir_all(&tools).unwrap();
        let record = f.env.home.join("brew-args");
        let brew = tools.join("brew");
        std::fs::write(
            &brew,
            format!("#!/bin/sh\necho \"$@\" > '{}'\nexit 3\n", record.display()),
        )
        .unwrap();
        std::fs::set_permissions(&brew, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = f
            .env
            .clone()
            .with_var("HOMEBREW_PREFIX", prefix.as_os_str())
            .with_var("PATH", tools.as_os_str());
        let exe = prefix.join("Cellar/claude-swap/0.1.0/bin/cswap");
        let server = release("v0.2.0", NEW_BINARY, &sha(NEW_BINARY));
        let out = upgrade_with(&env, &exe, &latest(&server), Some(TARGET));
        assert_eq!(out.code, 3, "brew's exit code is returned");
        assert_eq!(
            std::fs::read_to_string(&record).unwrap().trim(),
            "upgrade claude-swap"
        );
        assert!(server.paths().is_empty());
    }

    #[test]
    fn sums_parsing() {
        let a = "a".repeat(64);
        let b = "B".repeat(64);
        let sums = format!("{a}  cswap-x\n{b} *cswap-y.exe\nshort  cswap-z\n");
        assert_eq!(expected_sum(&sums, "cswap-x"), Some(a));
        assert_eq!(expected_sum(&sums, "cswap-y.exe"), Some("b".repeat(64)));
        assert_eq!(expected_sum(&sums, "cswap-z"), None);
        assert_eq!(expected_sum(&sums, "cswap"), None);
    }

    #[test]
    fn asset_names() {
        assert_eq!(
            binary_asset("aarch64-apple-darwin"),
            "cswap-aarch64-apple-darwin"
        );
        assert_eq!(
            binary_asset("x86_64-pc-windows-msvc"),
            "cswap-x86_64-pc-windows-msvc.exe"
        );
    }
}
