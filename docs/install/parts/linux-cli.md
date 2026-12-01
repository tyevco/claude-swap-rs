## 1. Install the CLI

The Linux builds are static musl binaries: one file, no system libraries, any distribution. Pick
`x86_64-unknown-linux-musl` or `aarch64-unknown-linux-musl` to match `uname -m`:

```sh
VERSION=0.1.0                                  # the release you want
TARGET="$(uname -m)-unknown-linux-musl"        # x86_64 or aarch64
curl -LO "https://github.com/tyevco/claude-swap-rs/releases/download/v$VERSION/cswap-$VERSION-$TARGET.tar.gz"
curl -LO "https://github.com/tyevco/claude-swap-rs/releases/download/v$VERSION/SHA256SUMS"
sha256sum -c SHA256SUMS --ignore-missing
tar -xzf "cswap-$VERSION-$TARGET.tar.gz"
mkdir -p ~/.local/bin
mv "cswap-$VERSION-$TARGET"/{cswap,claude-swap} ~/.local/bin/
cswap --version
```

Most distributions put `~/.local/bin` on `PATH` at login once it exists; if `cswap` is not found,
add `export PATH="$HOME/.local/bin:$PATH"` to your shell's rc file. Homebrew on Linux will work
the same way as on macOS once the tap is published (`brew install tyevco/tap/claude-swap`).

## 2. Add your accounts

Sign in to Claude Code as usual, then:

```sh
cswap add          # the account Claude Code is signed in as
cswap login        # sign in to another account and add it
cswap list
```

Claude Code keeps its credential in `~/.claude/.credentials.json` on Linux; cswap keeps backups
under `$XDG_DATA_HOME/claude-swap` (default `~/.local/share/claude-swap`).
