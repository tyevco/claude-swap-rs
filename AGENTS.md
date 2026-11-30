# Working on claude-swap (Rust)

claude-swap switches Claude Code between accounts. It reads and writes people's login
credentials, so a careless change can cost someone their stored logins.

Read [docs/architecture.md](docs/architecture.md) first.

## Commands

- `cargo test --all` runs everything. `cargo test -p cswap-core paths::` runs one module.
- `cargo fmt --all` and `cargo clippy --all-targets -- -D warnings` must pass; CI runs both.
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
