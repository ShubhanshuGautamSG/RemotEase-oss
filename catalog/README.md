# Official plugin catalog

Staged inputs for the signed plugin index the release pipeline publishes
as `plugins-index.json` next to `update.json` — the catalog
`remotease.plugin_index_url` points at by default. Layout:

    catalog/index.toml               — manifest: schema_version + one [[entries]] table per published version
    catalog/<id>.wasm                — plugin bytes (their sha256 is computed at index build, never trusted);
                                       allowed only when the id publishes a single version
    catalog/<id>@<version>.wasm      — per-version bytes, required for every entry of a multi-release id
    catalog/<file>.wasm.sig          — optional publisher sidecar "<publisher>:<base64>", named
                                       after the exact wasm file it signs

`[[entries]]` is one table per (id, version) — the Registry page renders
one row per entry and the backend picks the highest semver for
install/update, so a plugin may appear once per published version but
never twice at the same version. A multi-release id must stage
`<id>@<version>.wasm` for every entry; the unversioned `<id>.wasm` name
is only a single-release shorthand so a missing artifact can never
silently sign another version's bytes into an entry's row. Sidecars
follow the same binding — `<id>@2.0.0.wasm` reads its signature only
from `<id>@2.0.0.wasm.sig`.

`index.toml` opens with `schema_version = <N>` — the plugin index schema
the catalog targets. `scripts/verify-tag.sh` refuses a release whose
catalog `schema_version` differs from the workspace's supported ABI
(`remotease_plugin_abi::ABI_VERSION`), so a tag never ships a catalog
its binaries cannot read.

Each `[[entries]]` table is the field set documented in
[docs/plugins.md](../docs/plugins.md#distributing-plugins). `wasm_url`
must be `https://` and point at wherever the plugin bytes are actually
hosted (e.g. a release asset URL) — the index pins them by sha256 before
any byte lands in `plugins/`.

When `index.toml` is present, the `plugin-index` job in
[docs/release.yml](../docs/release.yml) runs
`scripts/plugin-index.sh catalog` — signing the index with the same
`REMOTEASE_RELEASE_KEY` as `update.json` under the
`remotease-plugin-index-v1` domain — and attaches `plugins-index.json`
PLUS every staged `*.wasm`/`*.wasm.sig` to the release as assets, so a
`wasm_url` pointing at this release's asset URLs works out of the box
(`https://github.com/.../releases/download/<tag>/<file>`). Without
`index.toml` the job skips cleanly, so a release with no catalog changes
publishes no index.

Preview locally (uses a fixture key, never the release secret):

```bash
REMOTEASE_RELEASE_KEY_FILE=<seed.b64> scripts/plugin-index.sh catalog
# writes catalog/plugins-index.json (gitignored — a build artifact)
```
