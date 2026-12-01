# Install on macOS

For Apple silicon and Intel Macs. The CLI comes from a release archive, the tray app from a
disk image on the same release.

## 1. Install the CLI

### From a release

Check which Mac you have (`uname -m`: `arm64` is Apple silicon, `x86_64` is Intel), then download
the matching archive from [Releases](https://github.com/tyevco/claude-swap-rs/releases):

```sh
VERSION=0.1.1                      # the release you want
TARGET=aarch64-apple-darwin        # x86_64-apple-darwin on Intel
curl -LO "https://github.com/tyevco/claude-swap-rs/releases/download/v$VERSION/cswap-$VERSION-$TARGET.tar.gz"
curl -LO "https://github.com/tyevco/claude-swap-rs/releases/download/v$VERSION/SHA256SUMS"
shasum -a 256 -c SHA256SUMS --ignore-missing
tar -xzf "cswap-$VERSION-$TARGET.tar.gz"
mkdir -p ~/.local/bin
mv "cswap-$VERSION-$TARGET"/{cswap,claude-swap} ~/.local/bin/
```

Make sure `~/.local/bin` is on your `PATH` (add `export PATH="$HOME/.local/bin:$PATH"` to
`~/.zshrc`), then check:

```sh
cswap --version
```

A file downloaded with a browser carries the quarantine flag and Lighthouse refuses to run the
unsigned binary. `curl` does not set the flag; if you used a browser, clear it:

```sh
xattr -d com.apple.quarantine ~/.local/bin/cswap ~/.local/bin/claude-swap
```

### With Homebrew (once the tap is published)

The formula is ready but not published yet. Once the tap exists:

```sh
brew install tyevco/tap/claude-swap
```

### From source

See [Building the CLI from source](index.md#building-the-cli-from-source).

## 2. Add your accounts

Sign in to Claude Code as usual, then:

```sh
cswap add                 # the account Claude Code is signed in as
cswap login               # sign in to another account and add it
cswap list
```

macOS asks for Keychain access the first time cswap reads Claude Code's credential. Choose
**Always Allow**; see [Keychain prompts](../reference/troubleshooting.md#keychain-prompts).

## 3. Run auto-switch in the background (optional)

```sh
cswap service install
cswap service status
```

This registers a LaunchAgent (`~/Library/LaunchAgents/io.github.tyevco.cswap.auto.plist`) that
runs `cswap auto` from every login and logs to `~/Library/Logs/cswap-auto.log`. See
[Background service](../use/service.md).

## 4. Install the tray app (optional)

The tray app is a menu bar item and a dashboard window.

### From a release

Download `cswap_<version>_aarch64.dmg` (Apple silicon) or `cswap_<version>_x64.dmg` (Intel) from
[Releases](https://github.com/tyevco/claude-swap-rs/releases), check it against `SHA256SUMS`
(`shasum -a 256 -c SHA256SUMS --ignore-missing`), open it and drag **cswap** into Applications.
`cswap_<version>_<arch>.app.tar.gz` is the same app without the disk image.

The app is not notarized, so Lighthouse blocks its first launch. Open it once, then choose
System Settings ▸ Privacy & Security ▸ **Open Anyway** (on macOS 14 and older a right-click ▸
**Open** also works). Or clear the quarantine flag before the first launch:

```sh
xattr -dr com.apple.quarantine /Applications/cswap.app
```

The app carries its own `cswap` at `/Applications/cswap.app/Contents/MacOS/cswap`, which its
**Sign in to another account…** runs. That copy is not on your `PATH`; for the terminal, install
the CLI as in step 1.

The app updates itself: when a newer release is out it offers **Install & restart**, which
replaces `cswap.app` where it is and relaunches it ([Updates](../use/tray.md#updates)). The CLI
from step 1 is separate; update it with `cswap upgrade`.

### From source

You need Xcode's command line tools (`xcode-select --install`), Rust, Node 24 and pnpm.

```sh
git clone https://github.com/tyevco/claude-swap-rs
cd claude-swap-rs/apps/tray
npx -y pnpm@9.15.0 install
npx -y pnpm@9.15.0 tauri build --bundles app
cp -R ../../target/release/bundle/macos/cswap.app /Applications/
```

A source build does not bundle `cswap`; **Sign in** then runs the one on your `PATH`.

### Opening it

`cswap tui`, `cswap watch` and `cswap menubar` open the app by its bundle identifier wherever it
is installed. Unsigned-app details: [Unsigned app warnings](../reference/troubleshooting.md#unsigned-app-warnings).

![The dashboard on macOS](/screenshots/macos-overview-light.png){.only-light}
![The dashboard on macOS](/screenshots/macos-overview-dark.png){.only-dark}

The app lives in the menu bar. With many menu bar items, a MacBook's notch can hide it; see
[Menu bar overflow](../reference/troubleshooting.md#the-menu-bar-icon-is-missing-macos).

To start it at login, turn on Settings ▸ **Start at login** in the app.
