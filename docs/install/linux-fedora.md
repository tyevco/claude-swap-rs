# Install on Fedora and RHEL

Fedora 39 or newer. The CLI runs on any RHEL-family release; building the tray app there is
untested (some of its libraries come from EPEL, if at all).

<!--@include: ./parts/linux-cli.md-->

<!--@include: ./parts/linux-service.md-->

## 4. Install the tray app (optional)

<!--@include: ./parts/linux-tray-release.md-->

### From a release

```sh
VERSION=0.1.1   # the release you want
BASE="https://github.com/tyevco/claude-swap-rs/releases/download/v$VERSION"
curl -LO "$BASE/cswap-${VERSION}-1.x86_64.rpm"
curl -LO "$BASE/SHA256SUMS"
sha256sum -c SHA256SUMS --ignore-missing
sudo dnf install "./cswap-${VERSION}-1.x86_64.rpm"
```

### From source

::: warning Not tested in CI
These package names come from the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/#linux);
CI builds the tray app on Ubuntu only.
:::

```sh
sudo dnf check-update
sudo dnf install -y webkit2gtk4.1-devel libappindicator-gtk3-devel librsvg2-devel \
  libxdo-devel openssl-devel curl wget file
sudo dnf group install -y "c-development"   # "Development Tools" on older releases and RHEL
```

<!--@include: ./parts/linux-tray.md-->

To build only the `.rpm`, use `npx -y pnpm@9.15.0 tauri build --bundles rpm`, then
`sudo dnf install ./target/release/bundle/rpm/cswap-*.rpm` from the repository root.

<!--@include: ./parts/linux-tray-desktop.md-->
