# Install on Ubuntu and Debian

Ubuntu 22.04 or newer, Debian 12 or newer (WebKitGTK 4.1 is needed only for the tray app).

<!--@include: ./parts/linux-cli.md-->

<!--@include: ./parts/linux-service.md-->

## 4. Build the tray app (optional)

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
