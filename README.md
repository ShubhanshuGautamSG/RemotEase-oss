# Remotease

[![ci](https://github.com/ShubhanshuGautamSG/RemotEase-oss/actions/workflows/ci.yml/badge.svg)](https://github.com/ShubhanshuGautamSG/RemotEase-oss/actions/workflows/ci.yml) [![licence: MIT](https://img.shields.io/badge/licence-MIT-blue.svg)](LICENSE)

Easily manage and set up remote VPS boxes — from a local web UI, a CLI, or
your AI coding agent. Remotease keeps your server inventory, secrets and
long-running jobs on **your** machine: no account, no cloud service, no
telemetry.

![Remotease inventory](ui/public/screenshots/wide.png)

**What it does:** import or provision (DigitalOcean, Hetzner, Vultr, Linode,
Oracle free tier) Linux boxes, harden them, set up remote dev (code-server),
run AI coding CLIs in remote shells, deploy local QEMU VMs, and extend it
with sandboxed Wasm plugins. Destructive actions stop at a human approval.

**Status:** early (0.x). Developed and tested on **Linux**. macOS and Windows
binaries are built by the release workflow but are not yet regularly tested;
expect rough edges there. Managed remote boxes must be Linux reachable over SSH.

## Requirements

- Linux, macOS or Windows (Linux is the tested platform)
- To build from source: Rust (stable, installed via [rustup](https://rustup.rs)),
  **Node.js 20.19+ or 22.12+**, and on Linux `libdbus-1-dev` + `pkg-config`
- Optional: QEMU for Local VMs; Chrome and `openssh-server` for the e2e tests

## Install & run

Download a release binary or desktop bundle from the
[Releases page](https://github.com/ShubhanshuGautamSG/RemotEase-oss/releases),
or build from source. **Build the UI first** — it is embedded in the binary,
and without this step the app shows a "UI build pending" placeholder page:

```bash
git clone https://github.com/ShubhanshuGautamSG/RemotEase-oss.git && cd RemotEase-oss
# Linux: the OS-keychain secrets backend needs libdbus dev files once
sudo apt-get install -y libdbus-1-dev pkg-config
(cd ui && npm ci && npm run build)
cargo build --release -p remotease-core --bin remotease
# binary: target/release/remotease
```

Serve the loopback web UI + API (default bind `127.0.0.1:7480`, data dir
`~/.remotease`):

```bash
remotease serve --print-token  # start the app and print the sign-in token
remotease --data-dir <dir> serve  # use a different data dir
remotease mcp                  # capability spine over MCP stdio (spawned agent CLIs)
```

`remotease-desktop` wraps the same `serve` in a native window + tray —
see [docs/desktop.md](docs/desktop.md) for the spawn model,
single-instance + window-state behavior, and the disabled-by-default
updater scaffolding. Release artifacts (per-OS binary tarballs and
desktop bundles) come from `.github/workflows/release.yml`, or build
a tarball locally with `scripts/package.sh`. Every release ships `SHA256SUMS`,
`SHA256SUMS.sig`, and `update.json`, ed25519-signed by the release
keypair (pubkey committed at `docs/release-pubkey.txt`);
`update.check` and `remotease update` verify that signature before
trusting any manifest field — see
[docs/releasing.md](docs/releasing.md).

```bash
remotease version            # build identity: version, git sha, build date
remotease update --dry-run   # verify + report the latest signed release
remotease update             # unix: self-replace the binary (keeps <exe>.bak)
                             # Windows prints manual-download steps instead
```

## The web UI

The `serve` UI is a token-gated SPA — paste the printed session token
once and it stays in `localStorage`, never in URLs or logs. On a fresh
install (empty inventory, no linked provider) a three-step, skippable
wizard offers "Link a provider" or "Import a VPS" before landing on
Inventory; after that the app goes straight to the shell: sidebar nav,
pages for Inventory / Import / Marketplace / Dev / Local VMs / Fleet /
Jobs / Terminal / Plugins. It follows the OS theme via `prefers-color-scheme` (manual
override: `data-theme` on `<html>`) and honours
`prefers-reduced-motion`.

The Terminal page can install a missing agent CLI in one click:
`cli.bootstrap` downloads a pinned, SHA256-verified standalone Node.js
into `<data-dir>/runtime/` and npm-installs the CLI into a managed
prefix — a durable, approval-gated job on first use — while
`cli.status` reports what is already installed. Spawned shells get the
managed dirs prepended to PATH; your own toolchains keep working. See
[docs/agent-shell.md](docs/agent-shell.md) for the shell model and
[docs/clis.md](docs/clis.md) for per-box CLI management.

## Secrets backend

The secrets store's master passphrase lives in the OS keychain by
default, falling back to `<data-dir>/secrets.key` (mode 0600). Pick the
backend with `secrets.backend` in `<data-dir>/config.json`, or
`REMOTEASE_SECRETS_BACKEND` for the current process only:

| `secrets.backend` | Reads | Notes |
|---|---|---|
| `auto` (default) | OS keychain, then `secrets.key` | A generated key is stored in every available backend; a pre-existing `secrets.key` keeps working and is migrated into the keychain |
| `keychain` | OS keychain (`secrets.key` is read only to migrate it) | Boot error when the build/platform has no OS keychain — use `auto` or `file` |
| `file` | `secrets.key` only | The pre-keychain behavior |

The keychain entry is service `dev.remotease` / `master-key`: macOS
Keychain, Windows Credential Manager, or Secret Service (gnome-keyring /
KWallet) on Linux. The passphrase *is* the store's encryption key, so
moving where it lives never re-encrypts anything — an existing
`secrets.key` keeps unlocking the same store.

## Marketplace

Search VPS provider catalogs (DigitalOcean, Hetzner, Vultr, Linode, plus a guided free server on Oracle Cloud), link your own
provider API token, and provision a box as a durable approval-gated job —
find the cheapest plan that fits, approve the order, and it lands in
inventory key-only, ready to harden. Works offline against a bundled curated
catalog; `provider.sync` merges live prices once a token is linked.

See [docs/marketplace.md](docs/marketplace.md) for the link → search →
provision → cleanup flow and the cost/gating semantics.

## Remote dev

Turn any managed box into a one-click dev environment: `dev.setup`
installs code-server on the VPS as a durable job, `dev.open` hands you a
`http://127.0.0.1:<port>` URL through a managed SSH local forward —
loopback-only, no password to manage — `dev.remote_ssh` emits a
`vscode://` Remote-SSH deep link for native VS Code, and `dev.uninstall`
tears it down behind an approval gate.

See [docs/dev.md](docs/dev.md) for the setup → open → uninstall flow and
the loopback security model.

## Local VMs

One click deploys a lightweight GUI VM on the machine Remotease runs
on — QEMU (KVM when `/dev/kvm` is usable, TCG otherwise), a predefined
spec so there is nothing to configure, and an in-browser noVNC console
over the ticket-authenticated WS layer. Defaults: a ~40 MiB
sha256-pinned TinyCore live ISO that boots to a graphical desktop, 2
vCPU, 2 GiB RAM, an 8 GiB sparse data disk, user-mode NAT with a
loopback SSH forward, loopback VNC. Deploy runs as a durable job that
cleans up partial state on failure; destroy is the only gated
capability (`human_only`, parked at an approval checkpoint).

`localvm.deploy` with an empty input deploys the full predefined spec —
no required fields.

See [docs/localvm.md](docs/localvm.md) for the predefined spec, the
console bridge, and the host layout.

## Plugins

Remotease can load external sub-apps as `wasm32-wasip1` plugins. A plugin
provides capabilities on the same registry spine as the UI and agent —
sandboxed (no filesystem, no network, fuel- and memory-capped) with the
`remotease.*` host functions as its only outward door. A plugin that
declares `required_caps` runs no guest code until a human consents to
exactly that reach — consent is keyed on the `.wasm` bytes, so upgrades
re-ask. Approve/revoke from the Plugins page; revoke takes effect
without a restart. Plugins may also carry an ed25519 publisher
signature (`.wasm.sig` sidecar, verified against the local `plugins
trust` keystore) — a verified signature attests author identity only
and never bypasses consent, while a signature that fails to verify
fails closed (`signature_invalid`, never activated). Unsigned plugins
work under the normal consent rules.

```bash
remotease plugins install <path>.wasm   # validate + install into <data-dir>/plugins
remotease plugins list                  # installed plugins + consent state
remotease plugins search [query]        # browse the release-key-signed plugin catalog
remotease plugins install <id>          # stage a catalog plugin (consent still human-gated)
remotease plugins outdated              # installed vs catalog: update available / drifted
```

The catalog (`plugins-index.json`) is a release-key-signed index shipped
as a release asset — index trust is orthogonal to per-publisher trust,
and installing never bypasses consent (`remotease.plugin_index_url`
points at self-hosted catalogs).

See [docs/plugins.md](docs/plugins.md) for the consent model and
authoring guide, and
[crates/remotease-plugins/examples/hello-guest](crates/remotease-plugins/examples/hello-guest)
for a working example.

## Documentation

- **[docs/architecture](docs/architecture/README.md)**: system architecture, data flows and key sequences as diagrams, kept current on every merge to `main` (CI fails if they go stale). Open `docs/architecture/rendered/index.html` for the interactive viewer.
- [docs/approvals.md](docs/approvals.md): who can approve destructive jobs, and protecting approvals with a passkey
- [docs/getting-started.md](docs/getting-started.md) — install, first run, the tour, config
- [docs/plugins.md](docs/plugins.md) — plugin trust/consent model + authoring
- [docs/troubleshooting.md](docs/troubleshooting.md) — token, consent, jobs, bootstrap, keychain fixes
- [docs/marketplace.md](docs/marketplace.md) · [docs/dev.md](docs/dev.md) · [docs/localvm.md](docs/localvm.md) · [docs/agent-shell.md](docs/agent-shell.md) · [docs/clis.md](docs/clis.md) · [docs/desktop.md](docs/desktop.md) · [docs/telemetry.md](docs/telemetry.md) · [docs/releasing.md](docs/releasing.md)

## Security

The server binds loopback only and every call needs the session token; see
[SECURITY.md](SECURITY.md) for the model and how to report vulnerabilities.

## Contributing & licence

See [CONTRIBUTING.md](CONTRIBUTING.md) and the [Code of Conduct](CODE_OF_CONDUCT.md).
Remotease is released under the [MIT licence](LICENSE); third-party components
are listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
