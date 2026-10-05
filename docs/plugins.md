# Authoring Remotease plugins

A Remotease plugin is a `wasm32-wasip1` library that provides capabilities on
the same registry spine the web UI and agent use. Callers cannot tell a plugin
capability from a native one — the same schema validation, authz, audit, and
approval-gated job machinery applies.

This guide covers the manifest format, the ABI wire contract, the guest SDK,
sandbox limits, and installation. The full working example is
[`crates/remotease-plugins/examples/hello-guest`](../crates/remotease-plugins/examples/hello-guest).

## Quickstart

```bash
# Build the example plugin (a standalone crate — it has its own workspace)
cd crates/remotease-plugins/examples/hello-guest
cargo build --target wasm32-wasip1   # needs: rustup target add wasm32-wasip1

# Install into the platform's plugin directory (<data-dir>/plugins)
remotease plugins install target/wasm32-wasip1/debug/hello_guest.wasm

# Serve, then invoke the plugin's hello.greet capability like any other
remotease --print-token          # prints the bearer session token
TOKEN=...                        # the printed token
curl -s http://127.0.0.1:7480/api/cap/hello.greet \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"input": {"name": "world"}}'
# => {"greeting":"hello world"}
```

`remotease plugins list` and `GET /api/plugins` show installed plugins and the
capabilities each provides.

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
`not_found`, `permission_denied`, `invalid_input`, `internal`.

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
sorted order; a module that fails validation is logged and skipped — a bad
plugin never aborts boot.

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
| `marketplace` | `crates/apps/remotease-app-marketplace/src/bin/market_plugin.rs` | `market.search`, `market.provision` | see below |
| `dev` | `crates/apps/remotease-app-dev/src/bin/dev_plugin.rs` | `dev.setup`, `dev.status`, `dev.open`, `dev.close`, `dev.remote_ssh`, `dev.uninstall` | exactly what it calls: `ssh.exec`, `ssh.probe`, `ssh.forward`, `ssh.forward_status`, `ssh.forward_stop`, `inventory.vps.get`, `inventory.vps.list`, `inventory.dev.get`, `inventory.dev.set`, `inventory.dev.remove`, `vps.profile.write` |
| `clis` | `crates/apps/remotease-app-clis/src/bin/clis_plugin.rs` | `clis.list`, `clis.install`, `clis.upgrade`, `clis.remove` (`gated_steps: ["remove"]`) | exactly what it calls: `ssh.exec`, `ssh.probe`, `inventory.vps.get`, `inventory.clis.get`, `inventory.clis.set` |

The marketplace guest's manifest is a good gated-job example:
`market.provision` declares `destructive: true`, `long_running: true`, and
`gated_steps: ["create"]`, and its job handler drives the whole order through
`ctx.cap_call` + `ctx.job_checkpoint` — no filesystem, no network, no ambient
authority. Its `required_caps` is exactly what it calls:

```json
[
  "provider.list", "provider.link", "provider.plans", "provider.sync",
  "provider.create", "provider.status", "provider.wait", "provider.delete",
  "secrets.new_key", "inventory.vps.add", "inventory.vps.set_status",
  "ssh.probe"
]
```

Build the twins the same way as any plugin:

```bash
cargo build -p remotease-app-vps --bin vps_plugin --target wasm32-wasip1
cargo build -p remotease-app-marketplace --bin market_plugin --target wasm32-wasip1
cargo build -p remotease-app-dev --bin dev_plugin --target wasm32-wasip1
cargo build -p remotease-app-clis --bin clis_plugin --target wasm32-wasip1
```
