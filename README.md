# claude-swap (Rust)

Switch Claude Code between several accounts: a Rust rewrite of
[claude-swap](https://github.com/tyevco/claude-swap) with a cross-platform tray app
and **fallback accounts** (an account used only when every other one is out of quota).

It works on the same data as the Python version (same backup root, `sequence.json`,
Keychain items and `--json` output), so both can run side by side during the move.

**Status: under construction.**

**Documentation:** <https://tyevco.github.io/claude-swap-rs/> once Pages is on (source in [docs/](docs/);
preview with `pnpm docs:dev` there): install walkthroughs for macOS, Windows and Linux, the CLI
reference, the tray app and the auto-switch rules.

## Install

Download the archive for your platform from
[Releases](https://github.com/tyevco/claude-swap-rs/releases) (checksums in `SHA256SUMS`)
and put `cswap` (and its `claude-swap` alias) on your `PATH`; `cswap upgrade` updates it in
place. The tray app's installers (`.dmg`, `-setup.exe`, `.deb`, `.rpm`, AppImage) are on the same
release and carry `cswap` too. Per-platform steps, the tray app and `cswap service install` are in the
[install guide](docs/install/index.md).
