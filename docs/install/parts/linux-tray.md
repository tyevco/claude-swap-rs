Then build the app (Rust from [rustup](https://rustup.rs), Node 24 and pnpm):

```sh
git clone https://github.com/tyevco/claude-swap-rs
cd claude-swap-rs/apps/tray
npx -y pnpm@9.15.0 install
npx -y pnpm@9.15.0 tauri build
```

The packages land under `target/release/bundle/` at the repository root (`deb/`, `rpm/`,
`appimage/`). Install the one your distribution uses, or run the AppImage directly. A source build
does not bundle `cswap`; the app's **Sign in** then runs the one on your `PATH`.

