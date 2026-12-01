Each [release](https://github.com/tyevco/claude-swap-rs/releases) has the tray app for x86_64
Linux, built on Ubuntu 22.04 (so it runs where glibc is 2.35 or newer). On aarch64, build it from
source. Each package carries `cswap` beside `cswap-tray`, so the app's
**Sign in to another account…** works even without step 1:

| Package | Install | Where `cswap-tray` and `cswap` land |
|---|---|---|
| `cswap_<version>_amd64.deb` | `sudo apt install ./cswap_<version>_amd64.deb` | `/usr/bin`, on `PATH` |
| `cswap-<version>-1.x86_64.rpm` | `sudo dnf install ./cswap-<version>-1.x86_64.rpm` | `/usr/bin`, on `PATH` |
| `cswap_<version>_amd64.AppImage` | `chmod +x` it and run it | Inside the image only |

The package manager pulls in WebKitGTK and the other libraries the app links. A `cswap` from a
package lives in `/usr/bin`, which `cswap upgrade` cannot write; update it by installing the newer
package. If you also installed the CLI in step 1, the copy earlier on `PATH` (usually
`~/.local/bin`) is the one your terminal runs.
