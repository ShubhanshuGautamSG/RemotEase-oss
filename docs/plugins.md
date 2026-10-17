# Authoring Remotease plugins

A Remotease plugin is a `wasm32-wasip1` library that provides capabilities on
the same registry spine the web UI and agent use. Callers cannot tell a plugin
capability from a native one — the same schema validation, authz, audit, and
approval-gated job machinery applies.

This guide covers the trust and consent model, the manifest format, the
ABI wire contract, the guest SDK, sandbox limits, and installation. The
full working example is
[`crates/remotease-plugins/examples/hello-guest`](../crates/remotease-plugins/examples/hello-guest).
For the platform tour see [docs/getting-started.md](getting-started.md);
for consent-related errors see
[docs/troubleshooting.md](troubleshooting.md).

## Quickstart

```bash
# Build the example plugin (a standalone crate — it has its own workspace)
cd crates/remotease-plugins/examples/hello-guest
cargo build --target wasm32-wasip1   # needs: rustup target add wasm32-wasip1

# Install into the platform's plugin directory (<data-dir>/plugins)
remotease plugins install target/wasm32-wasip1/debug/hello_guest.wasm

# hello-guest declares required_caps: ["platform.echo"], so it installs
# awaiting consent — approve it (a human-only decision) before its
# capabilities exist. In the UI: the Plugins page shows an Approve
# button; over the API:
remotease token show             # prints the bearer session token
TOKEN=...                        # the printed token
curl -s http://127.0.0.1:7480/api/cap/plugin.consent \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"input": {"plugin_id": "hello"}}'
# => {"granted":true}

# Now invoke the plugin's hello.greet capability like any other
curl -s http://127.0.0.1:7480/api/cap/hello.greet \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"input": {"name": "world"}}'
# => {"greeting":"hello world"}
```

`remotease plugins list` and `GET /api/plugins` show installed plugins,
the capabilities each provides, and each plugin's consent state
(`consented` / `awaiting_consent`).

## Trust and consent

A plugin's capabilities only exist on the registry after a human has
consented to the reach its manifest declares:

- **Consent is keyed on `(plugin_id, wasm_sha256)`** — the SHA-256 of
  the `.wasm` bytes at grant time. Replacing the file — even same id,
  same version — drops the plugin back to unconsented until a human
  approves again. Re-consent on upgrade is expected, not an edge case.
  (Upgrading itself means removing the old `.wasm` from
  `<data-dir>/plugins/` and installing the new one — `plugins install`
  refuses a different file under the same name.) The UI's Approve button
  sends back the `wasm_sha256` of the bytes the listing displayed
  (`plugin.consent` accepts an optional `wasm_sha256` input), so a file
  swapped between listing and approval is refused rather than granted
  unseen — and a revoked plugin whose bytes never changed is never
  re-evaluated, let alone re-executed.
- **Awaiting consent means zero guest execution.** A plugin with
  non-empty `required_caps` and no matching consent row is
  manifest-evaluated only (under the fuel-capped context with host
  functions unavailable — the only execution it ever gets without
  consent). Its capabilities are never registered, so calls to them
  404. Boot `load_dir`, `install`, and `plugin.list` rescanning all
  apply the same gate.
- **Empty `required_caps` activates on install** — the plugin can only
  add capabilities, never reach outward, so there is nothing to
  consent to.
- `plugin.consent{plugin_id}` records the grant and activates the
  plugin immediately. It is **`human_only`**: agents can read and
  invoke capabilities, but must not grant themselves new reach.
- `plugin.revoke{plugin_id}` tombstones the plugin's consent row
  (`revoked=1`) and unregisters its capability adapters without a
  restart — subsequent calls 404. The tombstone is durable and denies
  even empty-`required_caps` plugins until a fresh `plugin.consent`
  grant clears it; revocation can only shrink reach, so both actors may
  call it.
- `plugin.list{}` returns every discovered plugin with `capabilities`,
  `required_caps`, `consented`, `awaiting_consent`, and the signature
  fields `verified_publisher` / `signature_invalid` — the same rows
  `GET /api/plugins` and the UI's Plugins page serve.

The wasm-bytes hash remains the consent anchor; M9 adds publisher
signatures on top of it.

### Plugin signatures and verified publishers

- **Scheme.** ed25519 over
  `b"remotease-plugin-v1\0" || <wasm bytes>` — the domain prefix pins
  signatures to this purpose so a key can't be replayed from another
  context. The signature lives in a sidecar next to the wasm file:
  `<name>.wasm.sig` containing a single line
  `<publisher>:<base64 signature>`. `plugins install` copies the
  sidecar alongside the wasm.
- **Publisher trust store.** Trusted publishers live in the
  `publishers` table in the inventory database
  (`name`, `pubkey` as base64 of the 32-byte ed25519 verifying key,
  `added_by`, `added_at`), managed via `PublisherStore`. Every scan
  verifies against the live store — rotating a publisher out takes
  effect on the next `plugin.list`/boot without touching the plugin
  files.
- **Fail-closed verdicts.** When a `.wasm.sig` exists, the signature
  must parse, the publisher must be in the store, and the signature
  must verify. Any failure marks the plugin `signature_invalid`: it is
  treated like a revoke tombstone — never activated, consent cannot
  repair it — and is surfaced in `plugin.list`/`GET /api/plugins` and
  the Plugins page with a danger badge and no Approve button. The
  recovery path is to fix the signature and re-install, or delete the
  sidecar (making the plugin unsigned again). An absent sidecar is
  simply unsigned: `verified_publisher = null`, normal consent rules
  apply, and unsigned plugins keep working.
- **Sig ≠ permission.** A verified signature attests *author identity*
  only — it changes who the UI attributes the plugin to, never what it
  may do. `required_caps` still needs a human grant, a signed plugin
  with empty `required_caps` activates under the same rules as an
  unsigned one, and a revoked tombstone still denies a signed plugin.
  Signature checks run on every scan (the sidecar can change without
  the wasm bytes changing).

Capability-name conflicts still fail at install:
`plugin.list`/`plugin.consent`/`plugin.revoke` are reserved names a
plugin can never declare, and no plugin may shadow a native capability.

### Key management

Publisher keys are local ed25519 keypairs generated and used by the
CLI — nothing is sent to or stored on the platform beyond the public
key:

```bash
remotease plugins keygen --out acme.key      # writes 0600 key file, prints the pubkey
remotease plugins trust add acme <b64>   # adds to the publishers table
remotease plugins sign hello.wasm --publisher acme --key acme.key
remotease plugins install hello.wasm         # copies hello.wasm.sig alongside
remotease plugins trust list                 # who the platform trusts
remotease plugins trust remove acme          # signature_invalid from the next scan
```

A key file is one line: `base64(<32-byte signing seed>)`, written mode
0600. Secret material stays in the key file and the user's filesystem —
it never enters logs, audit events, the API, or agent context. Losing
the private key means re-signing under a new publisher identity and
re-trusting it; `trust remove` never deletes installed plugins — their
signatures simply stop verifying and they go `signature_invalid`
(unsigned plugins were never affected).

## Writing a plugin

Depend on `remotease-plugin-sdk`, implement `PluginCapability` for each
capability, and invoke `plugin_main!` once at crate root:

```toml
[lib]
crate-type = ["cdylib"]

[dependencies]
remotease-plugin-sdk = { path = "<remotease>/crates/remotease-plugin-sdk" }
serde_json = "1"
```

```rust
use remotease_plugin_sdk::abi::{FlagsDecl, PluginCapabilityDecl, PluginManifest, SchemaDecl};
use remotease_plugin_sdk::{GuestError, PluginCapability, PluginCtx, plugin_main};
use serde_json::{Value, json};

#[derive(Default)]
struct Greet;

impl PluginCapability for Greet {
    fn decl() -> PluginCapabilityDecl {
        PluginCapabilityDecl {
            name: "hello.greet".to_string(),
            flags: FlagsDecl::default(),
            schema: SchemaDecl {
                input: json!({"type": "object"}),
                output: json!({"type": "object"}),
            },
            gated_steps: None,
        }
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let name = input.get("name").and_then(Value::as_str)
            .ok_or(GuestError::InvalidInput)?;
        ctx.log("greeting someone");
        Ok(json!({ "greeting": format!("hello {name}") }))
    }
}

plugin_main!(
    PluginManifest {
        abi: remotease_plugin_sdk::abi::ABI_VERSION,
        id: "hello".to_string(),
        name: "Hello Guest".to_string(),
        version: "0.1.0".to_string(),
        capabilities: Vec::new(),   // filled from the list below — never by hand
        required_caps: vec!["platform.echo".to_string()],
    },
    [Greet]
);
```

Rules that follow from the SDK:

- `PluginCapability::decl()` is static metadata; `call` receives a `PluginCtx`
  and the JSON `input`, and returns `Result<Value, GuestError>`.
- Capability impls must implement `Default` — `remotease_invoke` constructs a
  fresh instance per call, so per-call state cannot leak between invocations.
- `plugin_main!` emits all four exports, the `remotease.*` import
  declarations, and the name → impl dispatch table. It overwrites the
  manifest's `capabilities` field with the listed impls' `decl()`s, so the
  manifest can never drift from what the plugin actually dispatches.
- Guest code is synchronous. Long-running or gated work is expressed through
  jobs (`ctx.job_submit` / `ctx.job_checkpoint`), not async.
- A panic inside `call` is caught at the boundary and returned to the caller
  as an `internal` error — it never traps the host.
- Error message fidelity: `GuestError` carries only a wire code
  (`invalid_input`, `not_found`, `permission_denied`, `internal`, …) across
  the ABI — the host error's human-readable message does not survive
  `cap_call`. Guests should key behavior on the code, not parse messages;
  callers that need the detail can read it from the job log or audit trail
  on the host side.

## Manifest format

`remotease_manifest` returns a `PluginManifest` as JSON:

```json
{
  "abi": 1,
  "id": "hello",
  "name": "Hello Guest",
  "version": "0.1.0",
  "capabilities": [
    {
      "name": "hello.greet",
      "flags": { "destructive": false, "human_only": false, "long_running": false },
      "schema": { "input": {"type": "object"}, "output": {"type": "object"} },
      "gated_steps": ["gate"]
    }
  ],
  "required_caps": ["platform.echo"]
}
```

| Field | Meaning |
|---|---|
| `abi` | ABI revision; must equal `ABI_VERSION` (`1`) or the plugin is rejected at load |
| `id` | Stable plugin identifier; also scopes its kv namespace (`plugin:<id>`) |
| `name`, `version` | Display metadata surfaced by `GET /api/plugins` and `plugins list` |
| `capabilities[].name` | The capability name callers invoke, e.g. `hello.greet` |
| `capabilities[].flags` | `destructive` (runs only inside an approval-gated job), `human_only` (rejects `Actor::Agent`), `long_running` (callers should treat it as a job) |
| `capabilities[].schema` | `input`/`output` JSON schemas — wire-identical to the registry's `CapabilitySchema` |
| `capabilities[].gated_steps` | Optional. Step names that gate behind human approval when the capability runs as a durable job |
| `required_caps` | The `cap_call` allowlist — a call to any capability not listed here is `permission_denied` |

Load-time validation rejects: unparseable modules, `abi != 1`, an empty `id`,
duplicate capability names inside one manifest, a plugin id already loaded,
and any capability name already claimed — by another plugin or by a native
capability on the registry (a plugin may not shadow an existing name).

## ABI reference

ABI version: **`1`** (`remotease_plugin_abi::ABI_VERSION`).

All buffers cross the boundary as a `u64` packing `(ptr, len)` in guest linear
memory: `pack(ptr, len) = (ptr << 32) | len`.

### Exports the plugin must provide

| Export | Signature | Purpose |
|---|---|---|
| `remotease_manifest` | `() -> u64` | Returns the packed `PluginManifest` JSON. Evaluated under a fuel cap with host functions stubbed to fail — keep it pure data |
| `remotease_invoke` | `(u64) -> u64` | Takes a packed `InvokeRequest` JSON (`{"capability", "input", "in_job"}`), returns a packed `HostReply` JSON |
| `remotease_alloc` | `(u32) -> u32` | Allocates `len` bytes of guest memory for the host to write into |
| `remotease_dealloc` | `(u32, u32)` | Frees a buffer produced by `remotease_alloc` or returned by an export |
| `memory` | — | The guest's exported linear memory |

### `remotease.*` host functions (the only outward door)

Module name: `remotease`. Every function takes a packed request and returns a
packed `HostReply` (`{"ok": <value>}` on success, `{"err": {"code", "message"}}`
on failure — exactly one is set). `code` mirrors `CapabilityError::code()`:
`not_found`, `permission_denied`, `invalid_input`, `rate_limited`,
`internal`. (A guest's own `GuestError` produces the other four;
`rate_limited` arrives from `remotease.*` replies when the caller's
token bucket is empty, and `from_host_error` folds codes it doesn't
know into `Internal` with the message intact.)

| Import | Request payload | Reply `ok` | SDK wrapper |
|---|---|---|---|
| `cap_call` | `{"capability", "input"}` | The invoked capability's output | `ctx.cap_call(cap, input)` |
| `kv_get` | `{"key"}` | `{"found": bool, "value": ...}` (`found` distinguishes a stored `null` from an absent key) | `ctx.kv_get(key)` → `Option<Value>` |
| `kv_set` | `{"key", "value"}` | `true` | `ctx.kv_set(key, value)` |
| `kv_delete` | `{"key"}` | `true` | `ctx.kv_delete(key)` |
| `log` | `{"line"}` | `true` | `ctx.log(line)` — infallible guest-side; errors are dropped |
| `job_checkpoint` | `{"step"}` | `true`; `internal` when the invoke is not inside a job | `ctx.job_checkpoint(step)` |
| `job_submit` | `{"capability", "input", "requires_approval"}` | The new job id (`i64`) | `ctx.job_submit(cap, input, requires_approval)` |

Semantics worth knowing:

- `cap_call` runs the target through `Registry::invoke` under the **caller's**
  actor — a plugin is never an actor. The target must be declared in
  `required_caps`.
- `kv_*` operates only inside the plugin's own `plugin:<id>` namespace; a
  plugin cannot name another app's space.
- `job_checkpoint` is also checked guest-side (`ctx.in_job()`), so the failure
  is deterministic before the host sees the call.
- `job_submit` may only submit capabilities the plugin itself declared,
  is capped at 32 in-flight jobs per plugin, and always runs
  approval-gated when the declared capability has `gated_steps` — the
  submitter's `requires_approval` may only add gating, never drop it.
- `log` lines are truncated to 4 KiB at the host boundary and routed to
  tracing (plus the durable job log inside a job).

## Sandbox limits

Plugins run with no filesystem, no network, and no ambient authority: the
WASI view has no preopens, env, args, or stdio, and the only imports beyond it
are the `remotease.*` functions above.

Per invocation (a fresh `Store` is built per call — no state leaks across
invocations):

| Limit | Value |
|---|---|
| Fuel | 100,000,000 per invoke (~100M wasm instructions); exhaustion → `internal: "plugin exhausted fuel"` |
| Linear memory | 256 MiB |
| Epoch watchdog | 36,000 ticks × 100 ms ≈ 1 hour of wasm execution between host calls; the deadline refreshes after every `remotease.*` call, so wall time parked inside one (an approval-waiting checkpoint) never counts |
| Log line length | 4 KiB, clamped at the host boundary |

A plugin that fails to load or traps during an invoke never takes down the
host — the error is reported (`PluginError` at load, `CapabilityError` at
invoke) and every other plugin keeps serving.

## Installing

```bash
remotease plugins install <path>.wasm   # validates, then copies into <data-dir>/plugins
remotease plugins list                  # manifests of installed plugins
```

`install` first loads the candidate into a host that already contains every
installed module, then checks its declared names against the native
capabilities boot registers — plugin-id and capability-name conflicts fail
at install time rather than surfacing as a skipped load at the next boot.
The copy never overwrites: reinstalling identical bytes is a no-op, and a
different file under the same name is refused.

At boot, `remotease serve` loads every `*.wasm` under `<data-dir>/plugins` in
sorted order through the consent gate: a plugin with non-empty
`required_caps` and no matching consent row is manifest-evaluated but
never activated (it reports `awaiting_consent` in `remotease plugins
list`, `GET /api/plugins`, and the Plugins page until a human approves
it). A module that fails validation is logged and skipped — a bad
plugin never aborts boot.

## Distributing plugins

Beyond installing a local `.wasm` file, plugins can ship through a
**signed plugin index** — a JSON catalog (`plugins-index.json`) the
platform browses, installs from, and checks installed plugins against
for updates.

### Index format

```json
{
  "generated_at": 1791265027,
  "entries": [
    {
      "id": "vps-harden",
      "name": "VPS Harden",
      "version": "1.2.3",
      "publisher": "remotease",
      "wasm_url": "https://example.com/plugins/vps-harden-1.2.3.wasm",
      "wasm_sha256": "<64 hex chars>",
      "sig": "remotease:<base64-ed25519>",
      "abi": 1,
      "required_caps": ["ssh.exec"],
      "description": "Hardens a fresh VPS",
      "homepage": "https://example.com/vps-harden"
    }
  ],
  "signature": "release:<base64-ed25519>"
}
```

The index is a **pointer, not a store**: `wasm_url` (HTTPS only) fetches
the bytes and `wasm_sha256` pins them — the sha is verified before any
byte lands in `plugins/`. `sig` is the publisher-signed sidecar content
(`<publisher>:<base64>` — the same line a `<id>.wasm.sig` file carries;
empty when the plugin ships unsigned).

### Signing and verification

`signature` is ed25519 over `b"remotease-plugin-index-v1\0" ||` the
canonical JSON of `generated_at` + `entries` (compact, every object's
keys byte-sorted). It is signed with the **same release key** as
`update.json` (see [docs/releasing.md](releasing.md)) under its own
domain, so a signature can never be transplanted between protocols.
`plugin.index`/`plugin.install` verify the signature **before any field
is trusted** — an unverifiable index is an error, never a partial
fallback, and entry fields are validated after the signature gate.

The tooling that produces it is `scripts/plugin-index.sh`, run over a
catalog directory of `{id}.wasm` + optional `{id}.wasm.sig` + a
`plugins-index.toml` manifest:

```toml
# plugins-index.toml — one table per plugin
[[entries]]
id = "vps-harden"
name = "VPS Harden"
version = "1.2.3"
publisher = "remotease"
wasm_url = "https://example.com/plugins/vps-harden-1.2.3.wasm"
abi = 1
required_caps = ["ssh.exec"]
description = "Hardens a fresh VPS"
homepage = "https://example.com/vps-harden"   # optional
```

```bash
REMOTEASE_RELEASE_KEY_FILE=release-seed.b64 \
  scripts/plugin-index.sh catalog-dir   # writes catalog-dir/plugins-index.json
```

The script computes each `wasm_sha256` itself, carries the `.wasm.sig`
sidecar into `sig` (refusing when its publisher prefix disagrees with
the manifest), and emits exactly the byte form the verifier accepts —
`crates/remotease-platform-caps/tests/plugin_index_script.rs`
round-trips script output through `verify_index`.

### Two trust roots

Index trust and publisher trust are **orthogonal**:

- The **index** is signed by the release key — it attests the catalog,
  not any plugin author.
- Each entry's **`sig`** is verified at scan time against the
  *publisher's* key in the local `publishers` table (`remotease plugins
  trust`). A catalog plugin whose publisher isn't trusted locally still
  installs — it lands `unsigned` or `signature_invalid` and the normal
  consent rules decide execution.

A verified publisher signature never bypasses consent: `plugin.consent`
stays `human_only`, and a revoked tombstone still denies a signed
plugin. `plugin.install`/`plugin.update` stage bytes only — nothing
executes at install time.

### Consuming the catalog

```bash
remotease plugins search [query]    # browse the verified index
remotease plugins outdated          # installed vs catalog: outdated|drifted
remotease plugins install <id>      # stage <id>.wasm into plugins/ (a job)
remotease plugins update <id>       # same job, restricted to installed ids
```

The Plugins page shows the same catalog in its **Registry** section —
per-row publisher-trust hint, an *update available* badge, and a
`drifted` warning when the installed sha differs from the index's sha
for the same version. `drifted` means local tampering or a re-signed
release: it is reported but `plugin.update` refuses to overwrite it — a
human must re-install deliberately.

Install/update are `long_running` job-scoped capabilities (agents may
stage bytes; only a human consents them into execution). Downloads are
streamed with a byte cap and sha256-checked before any byte lands in
`plugins/`; the landed plugin reports `verified` / `unsigned` /
`signature_invalid` and the usual awaiting-consent flow takes over.

### Self-hosted catalogs

The index URL is config, not hardcoded: set `remotease.plugin_index_url`
in `<data-dir>/config.json` to point at your own catalog (default:
`plugins-index.json` attached to the repo's latest GitHub release). The
URL must be `https://` — the index URL is a trust root (it chooses which
`wasm_url`/`sha`/`sig` an install lands), so the platform refuses a
non-https value at startup rather than fetch a catalog over plaintext.
Self-hosted indexes must still be signed — the platform verifies against
the pinned release pubkey, so a private catalog needs a Remotease build
with your key, or the index must be signed by the upstream release key.

## The in-tree guest twins

Four bundled apps ship both natively and as wasm guests — real, non-toy
references for everything above. `REMOTEASE_VPS_AS_PLUGIN=1`,
`REMOTEASE_MARKET_AS_PLUGIN=1`, `REMOTEASE_DEV_AS_PLUGIN=1`, and
`REMOTEASE_CLIS_AS_PLUGIN=1` swap the
native registration for the plugin implementation; the wire interface is
identical either way.

| App | Guest source | Capabilities | `required_caps` |
|---|---|---|---|
| `vps` | `crates/apps/remotease-app-vps/src/bin/vps_plugin.rs` | `vps.list`, `vps.import`, `vps.probe`, `vps.harden`, `vps.profile.write` | the platform primitives it calls (`ssh.*`, `inventory.vps.*`, `secrets.*`, `sys.*`) |
| `marketplace` | `crates/apps/remotease-app-marketplace/src/bin/market_plugin.rs` | `market.search`, `market.provision` (`gated_steps: ["create"]`), `market.destroy` (`gated_steps: ["destroy"]`) | see below |
| `dev` | `crates/apps/remotease-app-dev/src/bin/dev_plugin.rs` | `dev.setup`, `dev.status`, `dev.open`, `dev.close`, `dev.remote_ssh`, `dev.uninstall` | exactly what it calls: `ssh.exec`, `ssh.probe`, `ssh.forward`, `ssh.forward_status`, `ssh.forward_stop`, `inventory.vps.get`, `inventory.dev.get`, `inventory.dev.set`, `inventory.dev.remove`, `vps.profile.write` |
| `clis` | `crates/apps/remotease-app-clis/src/bin/clis_plugin.rs` | `clis.list`, `clis.install`, `clis.upgrade`, `clis.remove` (`gated_steps: ["remove"]`) | exactly what it calls: `ssh.exec`, `ssh.probe`, `inventory.vps.get`, `inventory.clis.get`, `inventory.clis.set`, `inventory.clis.merge_tool` |

The marketplace guest's manifest is a good gated-job example:
`market.provision` declares `destructive: true`, `long_running: true`, and
`gated_steps: ["create"]`, and its job handler drives the whole order through
`ctx.cap_call` + `ctx.job_checkpoint` — no filesystem, no network, no ambient
authority. Its `required_caps` is exactly what it calls:

```json
[
  "provider.list", "provider.link", "provider.plans", "provider.sync",
  "provider.create", "provider.status", "provider.wait", "provider.delete",
  "secrets.new_key", "inventory.vps.add", "inventory.vps.list",
  "inventory.vps.set_status", "ssh.probe"
]
```

Build the twins the same way as any plugin:

```bash
cargo build -p remotease-app-vps --bin vps_plugin --target wasm32-wasip1
cargo build -p remotease-app-marketplace --bin market_plugin --target wasm32-wasip1
cargo build -p remotease-app-dev --bin dev_plugin --target wasm32-wasip1
cargo build -p remotease-app-clis --bin clis_plugin --target wasm32-wasip1
```
