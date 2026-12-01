# Install on Ubuntu and Debian

Ubuntu 22.04 or newer, Debian 12 or newer (WebKitGTK 4.1 is needed only for the tray app).

<!--@include: ./parts/linux-cli.md-->

<!--@include: ./parts/linux-service.md-->

## 4. Install the tray app (optional)

<!--@include: ./parts/linux-tray-release.md-->

### From a release

```sh
VERSION=0.1.1   # the release you want
BASE="https://github.com/tyevco/claude-swap-rs/releases/download/v$VERSION"
curl -LO "$BASE/cswap_${VERSION}_amd64.deb"
curl -LO "$BASE/SHA256SUMS"
sha256sum -c SHA256SUMS --ignore-missing
sudo apt install "./cswap_${VERSION}_amd64.deb"
```

### From source

Install the build dependencies. The first four are exactly what CI installs to build the tray app
on `ubuntu-latest`; the rest are the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/#linux):

```sh
sudo apt-get update
sudo apt-get install -y \
  libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libxdo-dev \
  build-essential curl wget file libssl-dev
```

<!--@include: ./parts/linux-tray.md-->

To build only the `.deb` (skipping the AppImage, which downloads extra tooling), use
`npx -y pnpm@9.15.0 tauri build --bundles deb`, then
`sudo apt install ./target/release/bundle/deb/cswap_*.deb` from the repository root.

<!--@include: ./parts/linux-tray-desktop.md-->
