# Releasing

For maintainers. Pushing a `v<version>` tag that matches the workspace version runs
`.github/workflows/release.yml`, which builds the CLI and the tray installers and publishes the
release ([what a release ships](../install/index.md#what-a-release-ships)).

## Update signing

The tray app [updates itself](../use/tray.md#updates) only from bundles signed with the
updater key. Its public half is `plugins.updater.pubkey` in `apps/tray/src-tauri/tauri.conf.json`,
built into every app; the private half signs each release in CI. Two repository secrets
(Settings ▸ Secrets and variables ▸ Actions) carry it:

| Secret | Value |
|---|---|
| `TAURI_SIGNING_PRIVATE_KEY` | The contents of the private key file |
| `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` | Its password |

With both set, the tray job builds with `createUpdaterArtifacts` (from
`tauri.release.conf.json`), uploads a `<asset>.sig` beside each bundle the updater installs, and
the release job writes `latest.json`: the version, a link to the release notes, the publish time,
and a download URL and signature per platform (`darwin-aarch64`, `darwin-x86_64`,
`windows-x86_64` with its `-nsis` and `-msi` variants, `linux-x86_64`). The app reads it from
`releases/latest/download/latest.json`, so a pre-release, which is never "latest", is never
offered.

Without the secret the release still builds and publishes every installer, with a warning in the
run, but has no signatures and no `latest.json`: installed apps do not see it as an update, and
their users install it by hand.

### The key

Generate a key pair once with the Tauri CLI, from `apps/tray`:

```sh
npx -y pnpm@9.15.0 tauri signer generate -w ~/.tauri/cswap-updater.key
```

It writes `cswap-updater.key` (the private key, encrypted with the password you give it) and
`cswap-updater.key.pub`. Put the `.pub` file's contents in `tauri.conf.json` and the private key
and password in the two secrets. Keep the private key and its password out of the repository and
somewhere backed up.

::: warning Losing or replacing the key
Every installed app trusts only the public key it was built with. A release signed with another
key fails their signature check, so they cannot update to it. If the key is lost or leaked,
publish one release signed with the old key that carries the new public key (when the old key is
still usable), or have users install the next release by hand.
:::
