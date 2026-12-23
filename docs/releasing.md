# Releasing Remotease

Maintainer runbook for cutting a `vX.Y.Z` release. The release workflow
lives at `.github/workflows/release.yml`.

## Prerequisites: the release keypair

Releases are signed with a dedicated ed25519 keypair — a trust root
**distinct** from plugin publisher keys (`remotease plugins keygen`
keys sign plugins, not releases). The public key is committed at
[`docs/release-pubkey.txt`](release-pubkey.txt) and embedded as
`RELEASE_PUBKEY` in `crates/remotease-platform-caps/src/update.rs`;
`update.check` / `remotease update` verify `SHA256SUMS.sig` against it
before trusting any manifest field.

The private key exists **only** as the `REMOTEASE_RELEASE_KEY` GitHub
secret — a base64-encoded 32-byte ed25519 seed. Generate a pair with:

```bash
openssl genpkey -algorithm ed25519 -out release-key.pem
# private half → GitHub secret REMOTEASE_RELEASE_KEY:
openssl pkey -in release-key.pem -outform DER | tail -c 32 | base64
# public half → docs/release-pubkey.txt (and RELEASE_PUBKEY const):
openssl pkey -in release-key.pem -pubout -outform DER | tail -c 32 | base64
```

Add it under **Settings → Secrets and variables → Actions → New repository
secret** named `REMOTEASE_RELEASE_KEY`. If the secret is absent the release
workflow does not fail: it still builds and attaches binaries and desktop
bundles, but skips the signed `SHA256SUMS`/`update.json` and the plugin index
(a warning is shown), so `remotease update` cannot offer that release. The
workflow only runs on tag pushes and manual dispatch (never on pull requests,
so fork code never sees the secret) and is skipped in forks.

Keep `release-key.pem` out of the repo; rotate by generating a new pair,
updating the secret, and committing the new pubkey.

## Release steps

1. **Bump the version** in the root `Cargo.toml` under
   `[workspace.package]` — every crate inherits it.
2. **Update `CHANGELOG.md`**: move `Unreleased` content into a
   `## [X.Y.Z] - YYYY-MM-DD` section.
3. **Commit and tag** exactly `vX.Y.Z`:

   ```bash
   git tag vX.Y.Z && git push origin vX.Y.Z
   ```

   The `verify-tag` job gates the whole release: it fails (and skips
   every build job) when the tag's `X.Y.Z` ≠ `[workspace.package].version`,
   or when a staged `catalog/plugins-index.toml` has an entry whose
   version is not semver or whose `abi` does not match
   `remotease_plugin_abi::ABI_VERSION`. Locally:
   `bash scripts/verify-tag.sh vX.Y.Z`.
4. The workflow builds the binary matrix and desktop bundles, then the
   `manifest` job runs `scripts/release-manifest.sh` — hashing every
   binary artifact into `SHA256SUMS`, signing it with
   `REMOTEASE_RELEASE_KEY`, and emitting `update.json` — and attaches
   everything to the GitHub release. When a plugin catalog ships, a
   separate `plugin-index` job runs `scripts/plugin-index.sh` over the
   staged `catalog/` dir and attaches `plugins-index.json` next to
   `update.json` — it is signed by the same `REMOTEASE_RELEASE_KEY`
   under the `remotease-plugin-index-v1` domain, and the job no-ops when
   `catalog/plugins-index.toml` is absent (see
   [docs/plugins.md](plugins.md#distributing-plugins)).
5. **Verify the release**: `remotease update --dry-run` on an older
   install should report the new version as available; `remotease
   update` on unix self-replaces (keeping `<exe>.bak`).

`workflow_dispatch` runs build all artifacts without the tag gate or the
manifest job — useful for testing packaging changes.

## What ships

| Artifact | Contents |
| --- | --- |
| `remotease-<ver>-<triple>.tar.gz` / `.zip` | `remotease` binary, `plugins/*.wasm` guests, `docs/`, `README.md` (zip on Windows) |
| `SHA256SUMS` | `sha256  name` per binary artifact, byte-sorted |
| `SHA256SUMS.sig` | ed25519 signature over `b"remotease-release-v1\0" \|\| `"<version>\n<tag>\n"` \|\| `SHA256SUMS` — version and tag are signed too |
| `update.json` | `{version, tag, sha256sums, signature}` — the machine-readable manifest `update.check` fetches |
| `plugins-index.json` | `{generated_at, entries, signature}` — the signed plugin catalog `plugin.index` fetches (when a catalog ships) |
| desktop bundles | Tauri output under `desktop/target/release/bundle/**` (`.deb`, `.msi`/`.exe`, `.dmg`, …) |

## Homebrew

Users install via the tap at
[ShubhanshuGautamSG/homebrew-remotease](https://github.com/ShubhanshuGautamSG/homebrew-remotease):

```bash
brew tap shubhanshugautamsg/remotease && brew install remotease
```

`Formula/remotease.rb` there is generated from the release's
`SHA256SUMS` + asset list by that repo's `scripts/bump-formula.sh` — a
scheduled workflow re-runs it, and it can be run by hand after cutting a
release or attaching more target tarballs. While this repo is private,
installs need `HOMEBREW_GITHUB_API_TOKEN` set to a read-capable PAT (the
formula downloads through the api.github.com asset endpoint, which also
works unauthenticated once the repo is public).

## Deferred items

Gated on provisioned keys/accounts — see the M9 plan for context:

- **OS code signing / notarization** (Apple Developer ID, MS cert):
  artifacts are sha256-pinned and ed25519-verified, but unsigned at the
  OS level — users bypass Gatekeeper/SmartScreen manually.
- **Desktop auto-updater**: the Tauri updater plugin is scaffolded but
  `active: false` until its signing keys exist. `remotease update`
  updates the CLI binary; desktop bundles reinstall manually for now.
- **Hosted plugin catalog content**: the signed-index format, tooling
  (`scripts/plugin-index.sh`), and install/update capabilities exist,
  but the upstream `plugins-index.json` release asset is only attached
  once a real catalog of plugins is curated — until then `plugin.index`
  fetches a 404 and self-hosters point `remotease.plugin_index_url` at
  their own signed index.
