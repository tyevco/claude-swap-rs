# Install

cswap is two pieces: the `cswap` command line (needed) and the tray app (optional). Pick your
platform for a step-by-step walkthrough.

| Platform | `cswap` CLI | Tray app | Background service |
|---|---|---|---|
| [macOS](macos.md) (Apple silicon, Intel) | Release archive; Homebrew once the tap is published | Build from source | LaunchAgent |
| [Windows](windows.md) (x86_64) | Release zip | Build from source | Scheduled task at logon |
| [Ubuntu and Debian](linux-debian.md) | Release archive (static musl) | Build from source | systemd user unit |
| [Fedora and RHEL](linux-fedora.md) | Release archive (static musl) | Build from source | systemd user unit |
| [Arch](linux-arch.md) | Release archive (static musl) | Build from source | systemd user unit |
| [Any Linux](linux-generic.md) (x86_64, aarch64) | Release archive (static musl) | Build from source | systemd user unit |

## What a release ships

Each [release](https://github.com/tyevco/claude-swap-rs/releases) has, per target:

| Asset | Contents |
|---|---|
| `cswap-<version>-<target>.tar.gz` (`.zip` on Windows) | `cswap`, its `claude-swap` alias, README, LICENSE |
| `cswap-<target>` (`.exe` on Windows) | The bare binary `cswap upgrade` downloads |
| `SHA256SUMS` | Checksums for every asset above |

Targets: `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-musl`,
`aarch64-unknown-linux-musl`, `x86_64-pc-windows-msvc`. The Linux builds are static, so one file
runs on any distribution.

::: info Not shipped yet
- **Tray app installers.** Releases carry the CLI only; bundling the tray app is still to do, so
  build it from source (each platform page says how).
- **Homebrew.** The formula is ready but publishing it waits for a tap repository. Once the tap is
  published: `brew install tyevco/tap/claude-swap`.
- **Signing.** Nothing is code-signed or notarized yet, so macOS and Windows warn on first run. See
  [Troubleshooting](../reference/troubleshooting.md#unsigned-app-warnings).
:::

## Updating

`cswap upgrade` replaces the binary in place from the latest release (checked against
`SHA256SUMS`), or runs `brew upgrade` for a Homebrew install, and restarts an installed background
service onto the new build.

## Building the CLI from source

Any platform, with a Rust toolchain (1.89 or newer, from [rustup](https://rustup.rs)):

```sh
git clone https://github.com/tyevco/claude-swap-rs
cd claude-swap-rs
cargo install --locked --path crates/cli   # installs cswap and claude-swap into ~/.cargo/bin
```
