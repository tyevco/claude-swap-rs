### Opening it

`cswap tui`, `cswap watch` and `cswap menubar` start the app from beside `cswap`, from your
`PATH`, or from `/usr/bin` (where the `.deb` and `.rpm` put it); otherwise start it from your
application menu.

### The tray icon

The app's icon uses the StatusNotifierItem / AppIndicator protocol.

| Desktop | Tray icon |
|---|---|
| KDE Plasma, Xfce, Cinnamon, MATE, Budgie | Shown natively |
| GNOME (Ubuntu's default session includes it) | Needs the [AppIndicator and KStatusNotifierItem Support](https://extensions.gnome.org/extension/615/appindicator-support/) extension |
| Tiling WMs (sway, i3, Hyprland) | Needs a bar with a tray (waybar's `tray` module, i3bar) |

Without a tray the dashboard still works: open it with `cswap tui`. The window has its own menu
bar (File, Edit, Accounts, ...), and Settings ▸ **Start at login** writes an XDG autostart entry.

![The dashboard on Linux (Openbox, WebKitGTK 4.1)](/screenshots/linux-overview-light.png){.only-light}
![The dashboard on Linux (Openbox, WebKitGTK 4.1)](/screenshots/linux-overview-dark.png){.only-dark}

::: details The other views on Linux
![Switch view on Linux](/screenshots/linux-switch-light.png){.only-light}
![Switch view on Linux](/screenshots/linux-switch-dark.png){.only-dark}

![Auto view on Linux](/screenshots/linux-auto-light.png){.only-light}
![Auto view on Linux](/screenshots/linux-auto-dark.png){.only-dark}

![Settings view on Linux](/screenshots/linux-settings-light.png){.only-light}
![Settings view on Linux](/screenshots/linux-settings-dark.png){.only-dark}
:::

![The tray icon (top right) and the dashboard on a Linux desktop](/screenshots/linux-desktop.png)
