# Working on claude-swap (Rust)

claude-swap switches Claude Code between accounts. It reads and writes people's login
credentials, so a careless change can cost someone their stored logins.

Read [docs/reference/architecture.md](docs/reference/architecture.md) first.

## Commands

- `cargo test --all` runs everything. `cargo test -p cswap-core paths::` runs one module.
- `cargo fmt --all` and `cargo clippy --all-targets -- -D warnings` must pass; CI runs both.
- `npx -y pnpm@9.15.0 docs:build` in `docs/` builds the documentation site (VitePress) and
  fails on a dead link; CI runs it on every change to `docs/`.
- `tests/differential/run.sh` runs the Python and Rust `cswap` side by side in a Linux
  container (podman or docker) and diffs their `--json` output and files.

## Code

- This is a port. Each module says which Python module it reproduces; behaviour must match
  it unless a deliberate change is documented in the module's doc comment.
- **Never read process state directly.** Home, environment variables, platform, Keychain
  and clock come from `cswap_core::Env`. Tests build one with `Env::sandbox`, which also
  refuses writes outside the temp root: call `env.check_write(path)` on every final write
  target, after resolving symlinks.
- Put unit tests in the module (`#[cfg(test)] mod tests`). Port the Python tests for a
  module with it.
- CI runs Linux, macOS and Windows. Use `#[cfg]` per platform, never assume one.
- Never print or log a token or a credential file's contents.
- A claim about how Claude Code or Anthropic's endpoints behave needs evidence: the Claude
  Code version read, or what was measured. Carry the Python docstring's evidence over.
- `--json` output is a contract shared with the Python version. Add fields; never rename or
  remove one.
- Keep dependencies few; say why in the PR when adding one.
- Doc comments describe what the code does now and why, not how it got there.

## Documentation

`docs/` is a VitePress site: `guide/`, `install/`, `use/`, `reference/`, with the navigation in
`docs/.vitepress/config.ts`. Each topic has one home; link to it rather than copying it
(fragments shared by several install pages live in `docs/install/parts/` and are pulled in with
`<!--@include-->`). When you change behaviour a page describes, update that page in the same
change. How a mechanism works stays in the owning module's doc comment.

Screenshots and CLI output on the site come from the `demo` feature (debug builds only): a
sandboxed store of fictional accounts (`cswap_core::demo`), never a real home or Keychain.
`cargo run -p cswap --features demo -- list` prints demo output; the tray app's
`--demo-tour <dir>` steps through every view (on macOS it saves the snapshots itself;
`.github/workflows/screenshots.yml` captures Linux and Windows). Never show real accounts.
