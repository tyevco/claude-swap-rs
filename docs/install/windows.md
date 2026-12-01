# Install on Windows

For 64-bit Windows 10 and 11 (x86_64). The CLI comes from a release zip, the tray app from an
installer on the same release. The installer also brings `cswap`, so with it step 1 is optional.

## 1. Install the CLI

Download `cswap-<version>-x86_64-pc-windows-msvc.zip` and `SHA256SUMS` from
[Releases](https://github.com/tyevco/claude-swap-rs/releases). In PowerShell:

```powershell
$Version = "0.1.1"   # the release you want
$Zip = "cswap-$Version-x86_64-pc-windows-msvc.zip"
(Get-FileHash $Zip -Algorithm SHA256).Hash.ToLower()   # compare with its line in SHA256SUMS
$Dest = "$env:LOCALAPPDATA\Programs\cswap"
New-Item -ItemType Directory -Force $Dest | Out-Null
Expand-Archive $Zip -DestinationPath $env:TEMP\cswap -Force
Copy-Item "$env:TEMP\cswap\cswap-$Version-x86_64-pc-windows-msvc\*.exe" $Dest
```

Put that folder on your user `PATH` (no admin rights needed). The first line makes it permanent
for new terminals; the second applies it to the one you have open:

```powershell
[Environment]::SetEnvironmentVariable("Path", [Environment]::GetEnvironmentVariable("Path", "User") + ";$Dest", "User")
$env:Path += ";$Dest"
cswap --version
```

To build from source instead, see [Building the CLI from source](index.md#building-the-cli-from-source)
(needs the MSVC build tools).

## 2. Add your accounts

Sign in to Claude Code as usual, then:

```powershell
cswap add          # the account Claude Code is signed in as
cswap login        # sign in to another account and add it
cswap list
```

On Windows the credential is `%USERPROFILE%\.claude\.credentials.json` and backups live in
`%USERPROFILE%\.claude-swap-backup`.

## 3. Run auto-switch in the background (optional)

```powershell
cswap service install
cswap service status
```

This registers a scheduled task, `cswap-auto`, that runs `cswap auto` hidden at every logon (no
admin rights) and logs to `cswap-auto.log` in the backup root. See
[Background service](../use/service.md).

## 4. Install the tray app (optional)

### From a release

Download `cswap_<version>_x64-setup.exe` from
[Releases](https://github.com/tyevco/claude-swap-rs/releases), check it against `SHA256SUMS`
(`(Get-FileHash .\cswap_<version>_x64-setup.exe).Hash.ToLower()`) and run it.

The installer is not code-signed, so SmartScreen shows "Windows protected your PC": choose
**More info ▸ Run anyway**. It installs for your user only, with no admin rights:

- `cswap-tray.exe` and `cswap.exe` go into `%LOCALAPPDATA%\cswap`, with a Start menu entry.
- That folder is added to your user `PATH`, so a terminal opened afterwards runs `cswap`. If you
  also installed the CLI in step 1, the folder listed first on `PATH` wins; keep one of the two.
- Uninstalling (Settings ▸ Apps) removes the folder from `PATH` again.

The app's **Sign in to another account…** runs the `cswap.exe` beside it. The app updates itself
and that `cswap.exe` with it: when a newer release is out it offers **Install & restart**, which
runs the new setup without questions and relaunches the app
([Updates](../use/tray.md#updates)). Installing a newer release by hand over it works too.

`cswap_<version>_x64_en-US.msi` is the same app for managed installs: it asks for admin rights,
installs into `%ProgramFiles%\cswap` for every user and does not change `PATH`. It updates itself
the same way, through the newer `.msi`, so each update asks for admin rights.

### From source

You need the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/#windows): the
Microsoft C++ Build Tools ("Desktop development with C++") and WebView2, which Windows 10 (since
2021 updates) and 11 already include. Plus Rust, Node 24 and pnpm.

```powershell
git clone https://github.com/tyevco/claude-swap-rs
cd claude-swap-rs\apps\tray
npx -y pnpm@9.15.0 install
npx -y pnpm@9.15.0 tauri build
```

The installers land in `target\release\bundle\msi\` and `target\release\bundle\nsis\` at the
repository root. A source build does not bundle `cswap.exe`; **Sign in** then runs the one on your
`PATH`.

### Opening it

`cswap tui`, `cswap watch` and `cswap menubar` start the app from beside `cswap.exe`, from
`%LOCALAPPDATA%\cswap` or `%ProgramFiles%\cswap`, or from your `PATH`; otherwise start it from the
Start menu. Unsigned-app details:
[Unsigned app warnings](../reference/troubleshooting.md#unsigned-app-warnings).

![The dashboard on Windows](/screenshots/windows-overview-light.png){.only-light}
![The dashboard on Windows](/screenshots/windows-overview-dark.png){.only-dark}

::: details The other views on Windows
![Switch view on Windows](/screenshots/windows-switch-light.png){.only-light}
![Switch view on Windows](/screenshots/windows-switch-dark.png){.only-dark}

![Auto view on Windows](/screenshots/windows-auto-light.png){.only-light}
![Auto view on Windows](/screenshots/windows-auto-dark.png){.only-dark}

![Settings view on Windows](/screenshots/windows-settings-light.png){.only-light}
![Settings view on Windows](/screenshots/windows-settings-dark.png){.only-dark}
:::

The app lives in the notification area. Windows may tuck a new icon under the **^** overflow
arrow; drag it onto the taskbar to keep it visible. The window has its own menu bar (File, Edit,
Accounts, ...). Turn on Settings ▸ **Start at login** to start it at sign-in.
