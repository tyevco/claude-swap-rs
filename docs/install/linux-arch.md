# Install on Arch

Arch Linux and derivatives (EndeavourOS, Manjaro).

<!--@include: ./parts/linux-cli.md-->

<!--@include: ./parts/linux-service.md-->

## 4. Build the tray app (optional)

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

There is no Arch package yet; run the AppImage, or copy `target/release/cswap-tray` next to
`cswap` in `~/.local/bin`.
