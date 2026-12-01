# Install

cswap is two pieces: the `cswap` command line (needed) and the tray app (optional). The tray
app's installers carry `cswap` too. Pick your platform for a step-by-step walkthrough.

| Platform | `cswap` CLI | Tray app | Background service |
|---|---|---|---|
| [macOS](macos.md) (Apple silicon, Intel) | Release archive; Homebrew once the tap is published | Build from source | LaunchAgent |
| [Windows](windows.md) (x86_64) | Release zip | Per-user installer (`-setup.exe`), `.msi` | Scheduled task at logon |
| [Ubuntu and Debian](linux-debian.md) | Release archive (static musl) | `.deb` (x86_64) | systemd user unit |
| [Fedora and RHEL](linux-fedora.md) | Release archive (static musl) | `.rpm` (x86_64) | systemd user unit |
| [Arch](linux-arch.md) | Release archive (static musl) | AppImage (x86_64) | systemd user unit |
| [Any Linux](linux-generic.md) (x86_64, aarch64) | Release archive (static musl) | AppImage (x86_64); source on aarch64 | systemd user unit |

## What a release ships

Each [release](https://github.com/tyevco/claude-swap-rs/releases) has the CLI, per target:

| Asset | Contents |
|---|---|
| `cswap-<version>-<target>.tar.gz` (`.zip` on Windows) | `cswap`, its `claude-swap` alias, README, LICENSE |
| `cswap-<target>` (`.exe` on Windows) | The bare binary `cswap upgrade` downloads |

Targets: `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-musl`,
`aarch64-unknown-linux-musl`, `x86_64-pc-windows-msvc`. The Linux builds are static, so one file
runs on any distribution.

And the tray app, each installer with `cswap` beside `cswap-tray`:

| Asset | Platform | Where `cswap-tray` and `cswap` land |
|---|---|---|
| `cswap_<version>_aarch64.dmg`, `cswap_<version>_x64.dmg` | macOS, Apple silicon / Intel | `cswap.app/Contents/MacOS/` (not on `PATH`) |
| `cswap_<version>_<arch>.app.tar.gz` | macOS | The same app without the disk image |
| `cswap_<version>_x64-setup.exe` | Windows, per user, no admin | `%LOCALAPPDATA%\cswap`, added to the user `PATH` |
| `cswap_<version>_x64_en-US.msi` | Windows, every user, admin | `%ProgramFiles%\cswap` (`PATH` unchanged) |
| `cswap_<version>_amd64.deb`, `cswap-<version>-1.x86_64.rpm` | Linux x86_64 | `/usr/bin` |
| `cswap_<version>_amd64.AppImage` | Linux x86_64 | Inside the image |

Each tray bundle the app updates itself from (the `.app.tar.gz`, `-setup.exe`, `.msi` and
`.AppImage`) has a `<asset>.sig` signature beside it, and `latest.json` lists them for the app's
updater ([Updates](../use/tray.md#updates)). `SHA256SUMS` has a checksum line for every asset.

::: info Not shipped yet
- **Tray app on aarch64 Linux.** Build it from source (each Linux page says how).
- **Homebrew.** The formula is ready but publishing it waits for a tap repository. Once the tap is
  published: `brew install tyevco/tap/claude-swap`.
- **Signing.** Nothing is code-signed or notarized yet (the macOS app is ad-hoc signed only), so
  macOS and Windows warn on first run. See
  [Troubleshooting](../reference/troubleshooting.md#unsigned-app-warnings).
:::

## Updating

`cswap upgrade` replaces the binary in place from the latest release (checked against
`SHA256SUMS`), or runs `brew upgrade` for a Homebrew install, and restarts an installed background
service onto the new build.

The tray app updates itself, and the `cswap` it carries with it: it checks at launch and every
6 hours and offers **Install & restart** ([Updates](../use/tray.md#updates)). That covers the
macOS app, both Windows installers and the AppImage. A `.deb` or `.rpm` is updated by installing
the newer package; the app tells you when one is out. `cswap upgrade` leaves a copy inside the app
or a package alone and says how that copy updates.

## Building the CLI from source

Any platform, with a Rust toolchain (1.89 or newer, from [rustup](https://rustup.rs)):

```sh
git clone https://github.com/tyevco/claude-swap-rs
cd claude-swap-rs
cargo install --locked --path crates/cli   # installs cswap and claude-swap into ~/.cargo/bin
```
