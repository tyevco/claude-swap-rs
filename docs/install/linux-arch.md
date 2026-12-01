# Install on Arch

Arch Linux and derivatives (EndeavourOS, Manjaro).

<!--@include: ./parts/linux-cli.md-->

<!--@include: ./parts/linux-service.md-->

## 4. Install the tray app (optional)

<!--@include: ./parts/linux-tray-release.md-->

### From a release

There is no Arch package; use the AppImage:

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

::: warning Not tested in CI
These package names come from the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/#linux);
CI builds the tray app on Ubuntu only.
:::

```sh
sudo pacman -Syu
sudo pacman -S --needed webkit2gtk-4.1 base-devel curl wget file openssl \
  libappindicator-gtk3 librsvg xdotool
```

<!--@include: ./parts/linux-tray.md-->

There is no Arch package; run the AppImage, or copy `target/release/cswap-tray` next to `cswap`
in `~/.local/bin`.

<!--@include: ./parts/linux-tray-desktop.md-->
