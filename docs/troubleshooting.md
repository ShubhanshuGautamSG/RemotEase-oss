# Troubleshooting

Symptom → cause → fix. Everything Remotease owns lives under the data
dir (`~/.remotease` unless `--data-dir` says otherwise), so most fixes
start by looking there. See [docs/getting-started.md](getting-started.md)
for the layout.

## Sign-in and the session token

**"Token rejected" / the sign-in screen keeps coming back.**

The token the UI wants is the `session_token` in
`<data-dir>/config.json` — print it any time with
`remotease --print-token` (or read the file directly). It's generated
once and persists across restarts until you rotate it
(`remotease token rotate`, or **Rotate session token** on the Jobs page).
Sign out only clears the browser's copy (`localStorage` key
`remotease.session_token`), so paste the same one again. After a rotation,
other clients — including running `remotease mcp` bridges — need the new
token (or a restart). If you deleted or regenerated `config.json`, a new
token was minted — re-print it.

**The API answers 401 on every call.**

Every `/api/*` route except `/api/health` requires
`Authorization: Bearer <session_token>`. Browser WS connections do *not*
carry the token — they mint a single-use, 30-second ticket via
`POST /api/ws-ticket` and pass `?ticket=` on the upgrade. A used or
expired ticket 401s, and tickets live in-process: restarting `serve`
invalidates all of them. Non-browser clients may still pass `?token=`
on `/ws/*` (deprecated compat), but the UI never does.

**`refusing to bind …: the Remotease API must listen on loopback only`.**

By design — the API trusts its bearer token completely, so it only
listens on `127.0.0.1`. Fix the `bind` in `config.json` (or drop the
override) to a loopback address. To reach the UI from another machine,
SSH-forward the port instead of rebinding.

## Jobs

**A job sits at `awaiting` forever.**

That's the approval gate, not a hang. Destructive steps pause there
until a human approves — open the job on the Jobs page and approve it
(`POST /api/jobs/{id}/approve`). Agents hit the same gate; there is no
way for a job to skip it.

**Jobs show `interrupted` after a restart or crash.**

Expected. At every boot `resume_pending` marks rows that were in-flight
when the process died as `interrupted`, keeping their checkpoint in the
record. The job did not complete — run the capability again to retry.
Durable steps are written to be re-run safely (an already-installed CLI,
an already-created VPS shows up in `cli.status`/inventory, so the retry
converges rather than duplicating).

## Plugins

**A plugin installed fine but its capabilities 404.**

Check the Plugins page (or `remotease plugins list`,
`GET /api/plugins`): if it shows `awaiting_consent`, the plugin
declared `required_caps` and is manifest-evaluated only — no guest code
runs and its capabilities are never registered. Approve it on the
Plugins page (or `plugin.consent`). A plugin with empty `required_caps`
activates on install and never shows this state.

**It was working, now it wants consent again.**

Consent is keyed on `(plugin_id, wasm_sha256)` — the `.wasm` bytes
changed. Upgrades, rebuilds, and tampering all look identical to the
store, so re-approval is the correct response, not a bug. To upgrade:
remove the old file from `<data-dir>/plugins/`, run `remotease plugins
install` on the new build (`install` refuses a different file under the
same name), then re-consent.

**`plugin.consent` fails when an agent calls it.**

`plugin.consent` is `human_only` — an agent must not grant itself
capabilities. Consent from the UI (the human session) instead.
`plugin.revoke` works for both actors and takes effect without a
restart.

**A plugin fails to load at boot.**

Boot logs the reason and skips the module — a bad plugin never aborts
`serve`. Common causes: `abi != 1`, an empty `id`, a capability name
already claimed (by a native capability or another plugin — names are
global), or unparseable wasm. `remotease plugins install` runs the same
validation before copying, so install-time errors surface early.

## Agent CLIs (`cli.bootstrap`)

**`cli.bootstrap` fails with no network.**

It downloads a pinned, SHA256-verified Node.js dist into
`<data-dir>/runtime/` — that step needs the network. It fails cleanly;
retry when you're online. `cli.status` works offline (it only probes
what's installed). `aider` and `devin` are reported by `cli.status` but
aren't npm packages, so `cli.bootstrap` can't install them — install
them yourself and they'll be picked up.

**A checksum mismatch on the Node download.**

The dist SHA256 is pinned in the source; a mismatch means the download
was corrupted or intercepted — the install aborts rather than trust the
bytes. Retry; if it persists, treat it as a network problem, not a
Remotease one.

## Secrets backend

**Boot fails resolving the master key / keychain errors.**

`secrets.backend: "keychain"` errors at boot when the platform has no
OS keychain. On Linux the keychain is Secret Service (gnome-keyring /
KWallet) — a headless box may not run one. Fix: use `"auto"` (default —
keychain, then `<data-dir>/secrets.key`) or `"file"`, in
`config.json` or per-process via `REMOTEASE_SECRETS_BACKEND`. Switching
never re-encrypts the store — the passphrase *is* the key, and an
existing `secrets.key` keeps unlocking it either way.

## Rate limits and request size

**Calls return `429` / `rate_limited`.**

Each actor+capability gets a token bucket — 30 rps, burst 60 by
default, generous enough that the UI's 500 ms job polling never trips
it. The response body carries `retry_after_ms`. Tune in `config.json`
under the `remotease` object (`rate_limit_per_sec`,
`rate_limit_burst`) — only `rate_limit_per_sec: 0` disables limiting;
`rate_limit_burst: 0` would starve the bucket, turning every call
into a 429, not turn limiting off.

**Calls return `413`.**

A global 1 MiB request-body cap. No shipped route legitimately accepts
more — if you hit this you're sending something the API doesn't take.

## Local VMs

**`localvm.detect` reports `available:false`.**

QEMU isn't installed or isn't on `PATH`. The `hint` field names the
package set — `qemu-system-x86` + `qemu-utils` on Debian/Ubuntu. If
QEMU lives somewhere unusual, point `REMOTEASE_LOCALVM_QEMU_BIN` /
`REMOTEASE_LOCALVM_QEMU_IMG_BIN` at the binaries.

**Deploy works but the VM is very slow.**

`detect.accel` fell back to `tcg` — `/dev/kvm` exists but isn't
usable. Check `ls -l /dev/kvm`: your user needs the `kvm` group
(`usermod -aG kvm <user>`, new login) or equivalent permissions. Force
an accelerator with `REMOTEASE_LOCALVM_ACCEL=kvm|tcg` for debugging.

**Deploy fails at the `fetch` step.**

The default image is pinned to `https://tinycorelinux.net/...` and the
host must reach it. If the site is blocked, drop the same bytes in the
sha256-keyed cache yourself — `<data-dir>/localvm/images/<sha256>`
where `<sha256>` is `localvm.detect`'s `defaults.image_sha256` — and
deploy verifies and reuses it with no download. Local
`file:`/absolute-path images also work with
`REMOTEASE_LOCALVM_ALLOW_FILE_IMAGE=1`.

**The browser console is blank or refused.**

The `/ws/localvm/<name>/vnc` bridge only serves a *running* VM — a
`disconnected`/404 console means the guest exited or was stopped;
`localvm.start` it again. `connected` with no pixels means the guest
is still booting — TinyCore's desktop can take ~30 s under TCG.

## Still stuck?

Turn on the opt-in local event sink — `telemetry.enabled: true` in
`config.json` or `REMOTEASE_TELEMETRY=1` for one run — and attach
`<data-dir>/telemetry/events.jsonl` to your report. It records
capability names and outcome codes only (no payloads, secrets, IPs, or
hostnames), stays on your disk, and the `telemetry/` dir is never even
created while it's off. Details and the privacy boundary:
[docs/telemetry.md](telemetry.md).
