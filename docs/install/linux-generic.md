# Install on any Linux

The static musl build runs on any distribution and glibc version, x86_64 or aarch64 (including
Alpine, NixOS outside of Nix, and containers). Use this page for a distribution without its own
walkthrough.

<!--@include: ./parts/linux-cli.md-->

<!--@include: ./parts/linux-service.md-->

Without systemd (Alpine's OpenRC, runit, a container), `cswap service` cannot register anything.
Run `cswap auto` under your own supervisor, or from cron:

```sh
*/5 * * * * cswap auto --once --json >> ~/.cswap-auto.log 2>&1
```

## 4. Install the tray app (optional)

<!--@include: ./parts/linux-tray-release.md-->

### From a release

Use your distribution's package if it takes `.deb` or `.rpm` (see the table), or the AppImage:

```sh
VERSION=0.1.1   # the release you want
BASE="https://github.com/tyevco/claude-swap-rs/releases/download/v$VERSION"
curl -LO "$BASE/cswap_${VERSION}_amd64.AppImage"
curl -LO "$BASE/SHA256SUMS"
sha256sum -c SHA256SUMS --ignore-missing
mkdir -p ~/.local/bin
install -m 755 "cswap_${VERSION}_amd64.AppImage" ~/.local/bin/cswap-tray
cswap-tray &
```

Named `cswap-tray` beside `cswap`, the AppImage is what `cswap tui` opens. AppImages need FUSE 2
(`fuse2` on Arch, `libfuse2` on Debian-family distributions); without it, run it with
`--appimage-extract-and-run`.

### From source

The tray app links WebKitGTK 4.1, GTK 3, librsvg, libxdo and an AppIndicator library
(`libayatana-appindicator3` or `libappindicator3`), so it is not a static binary. Install their
development packages under your distribution's names (compare
[Ubuntu](linux-debian.md#from-source), [Fedora](linux-fedora.md#from-source)
and [Arch](linux-arch.md#from-source)).

<!--@include: ./parts/linux-tray.md-->

<!--@include: ./parts/linux-tray-desktop.md-->
