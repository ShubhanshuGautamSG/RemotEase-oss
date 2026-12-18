# Marketplace: find, buy, and import a VPS

The `marketplace` app searches VPS provider catalogs, links your own provider
API token, and provisions a box end-to-end as a durable approval-gated job —
the "find cheapest 4GB in Frankfurt → buy → import → ready" golden path.

Providers ship as adapters in `remotease-providers` (DigitalOcean, Hetzner,
Vultr). All provider HTTP lives host-side in the `provider.*` capabilities —
plugins and the UI reach provider APIs only through them. The app also ships
as a wasm guest twin (`market_plugin.wasm`); set `REMOTEASE_MARKET_AS_PLUGIN=1`
to run `market.*` from the plugin instead of the in-tree registration (see
[plugins.md](plugins.md)).

Every example below is a capability call on the loopback API; the Marketplace
page in the web UI drives the same calls.

```bash
remotease token show             # prints the bearer session token
TOKEN=...
```

## Link a provider

`provider.link` seals your token in the secrets store (`token:*` ref), proves
it against the provider API, and records the link. The raw token is never
logged, returned, or written to any table — audit rows store a one-way input
hash only.

```bash
curl -s http://127.0.0.1:7480/api/cap/provider.link \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"input": {"provider": "hetzner", "token": "<your-api-token>"}}'
# => {"provider":"hetzner","linked":true}
```

An invalid token is rejected (`permission_denied`) and leaves nothing behind.
Re-linking replaces the row and deletes the superseded token secret.
`provider.unlink` revokes a link and deletes the sealed token with it —
nothing orphan-able is left behind. `provider.list` shows every adapter with
`linked: true|false` and its regions; it never returns the token or its ref.

```bash
curl -s http://127.0.0.1:7480/api/cap/provider.list \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"input": {}}'
```

## Browse plans

`provider.plans` serves the cached catalog. Each provider's curated plan list
is bundled with Remotease and seeds the cache on first read, so browsing works
offline. `provider.sync` refreshes `live` rows from the provider API for every
linked provider — it overwrites live data but never deletes curated rows, and
a failing provider is reported in `errors` without stopping the others.

```bash
curl -s http://127.0.0.1:7480/api/cap/provider.sync \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"input": {}}'
# => {"synced":["hetzner"],"errors":[]}
```

`market.search` filters and sorts the merged catalog (cheapest first, more RAM
on ties):

```bash
curl -s http://127.0.0.1:7480/api/cap/market.search \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"input": {"provider": "hetzner", "region": "fsn1",
        "min_vcpu": 2, "min_ram_gb": 4, "min_disk_gb": 40,
        "max_price_usd": 15}}'
# => {"plans":[{"id":"cx33","provider":"hetzner","price_monthly_usd":…,"source":"live",…}]}
```

Each plan row carries `source: "curated" | "live"`, `fetched_at`, and a
`stale` flag so you can tell bundled baseline data from synced prices —
and never mistake stale pricing for live. Staleness is honest per
source: a `live` row is verified at its `provider.sync` instant
(`fetched_at`); a `curated` row only at the adapter catalog's
`catalog_verified_at` stamp (also returned on the row when known). A row
is `stale: true` when that verification stamp is missing or older than
the 30-day catalog TTL — the flag is computed at read time, so a row
never silently presents itself as fresh.

## Provision

`market.provision` submits a durable job and returns `job_id` immediately.
Nothing is ordered at submit time: the job runs its catalog read, then parks
at the `create` checkpoint — the approval gate where money moves. The pending
approval shows the provider, plan, region, and price; approving in the Jobs
UI (or `POST /api/jobs/{id}/approve`) releases it.

```bash
curl -s http://127.0.0.1:7480/api/cap/market.provision \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"input": {"provider": "hetzner", "plan_id": "cx33",
        "region": "fsn1", "name": "web-1"}}'
# => {"job_id": 7}
```

After approval the job generates a deploy SSH key (`secrets.new_key`), orders
the server (`provider.create` — flagged `destructive`), waits host-side for it
to become active (`provider.wait`), writes the inventory row with `key_ref`
— key-only from birth, no password path — and runs a best-effort `ssh.probe`.
A box that isn't answering yet lands as `unreachable` without failing the job.
The job result is `{vps, ip, monthly_usd}`.

If anything fails after the order exists, the job fails and logs the provider
`server_id` — it never auto-deletes. Cleanup is a deliberate, user-initiated
act via `market.destroy`:

```bash
curl -s http://127.0.0.1:7480/api/cap/market.destroy \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"input": {"provider": "hetzner", "server_id": "12345678"}}'
# => {"job_id": 5}   — parks at the "destroy" approval gate; approve via the Jobs page
```

`market.destroy` runs `provider.delete` past its `destroy` approval gate.
`provider.delete` itself is **job-scoped**: it refuses any invoke that isn't
inside a running job, so there is no ungated path to provider-side teardown
(the same job scope `provider.create` requires). It requires the provider to
be linked; inventory rows are informational and never block a destroy you
explicitly asked for.

In the web UI the same job is behind **Destroy server** on an Inventory row
for any provider-created box (one with a provider and an `external_id`). It
asks you to type the box's name, then opens the job, which waits at the
approval gate; **Forget** (the old Clean up) only removes the local row and
leaves the server running and billed.

The e2e suite exercises this against a loopback mock provider: debug builds
honour `REMOTEASE_TEST_PROVIDER_BASE_URL=http://127.0.0.1:<port>` to point
provider adapters at it. Release builds ignore the variable.

## Capability reference

| Capability | Purpose | Flags |
|---|---|---|
| `provider.list` | Adapter catalog + link status + regions | read |
| `provider.link` | Seal + validate a provider token | — |
| `provider.plans` | Cached catalog (curated seed + live rows) | read |
| `provider.sync` | Refresh `live` rows for linked providers | — |
| `provider.create` | Order a server | `destructive` — inside a job only |
| `provider.status` | One provisioning-state read | read |
| `provider.wait` | Poll until active (default 300s, max 600s; tolerates a few transient status errors) | `long_running` |
| `provider.delete` | Destroy a server | `destructive` — inside a job only |
| `provider.unlink` | Revoke a link + delete the sealed token | — |
| `market.search` | Filtered/sorted catalog view | read |
| `market.provision` | Provision job, approval-gated at `create` | `destructive`, `long_running` |
| `market.destroy` | Destroy job, approval-gated at `destroy` | `destructive`, `long_running` |


## Oracle Cloud — a free server in three steps

Oracle's **Always Free** tier includes a real VM (up to 2 ARM cores and 12 GB
RAM, or a tiny AMD one) at no cost, forever. The Marketplace page opens with
a guided card:

1. **Create a free Oracle account** (link in the card).
2. **Connect it:** in the Oracle Console open your profile → *API keys* →
   *Add API key → Generate API key pair*, download the private key, click
   *Add*, then paste the **Configuration file preview** into the card and
   choose the key file. Remotease checks the key against Oracle (one
   read-only call) and seals it like any provider token.
3. **Create free server:** pick a size and approve the job once.

Behind that click `create` finds or builds a small public network
(`remotease-vcn` + internet gateway + subnet), picks the newest Ubuntu
24.04 image for the shape, tries every availability domain (the free ARM
shape is often "out of host capacity" in just one), and installs your SSH
key with root key login, like every other provider box. When ARM capacity is
full everywhere the job fails with a plain message; the AMD Micro size is
nearly always available.

**Check before you order:** as soon as the account is connected the card runs
a read-only check (signed in? availability zones? Ubuntu images for ARM and
AMD? free-tier room left? network ready?) and lists each finding, so a problem
shows up before anything is created. Same from the CLI:
`remotease providers check oracle`.

**CLI:** `remotease providers add oracle` reuses `~/.oci/config` (the OCI
CLI's profile and key) if you have it, otherwise
`--token-file <config+key>`.

**When something goes wrong**, errors say what to do: a rejected signature
points at the fingerprint/key pairing, a not-found on launch explains the
user needs to be a tenancy administrator, a limit error explains the free
allowance (2 ARM cores / 12 GB in total, 2 Micro servers).

**Good to know**
- Always Free resources only exist in your **home region**, so the plan's
  region is `home` (the region from the pasted configuration).
- Oracle may reclaim a free server that is idle for a week (CPU, network and
  — on ARM — memory all under 20%).
- Free boot volumes share 200 GB in total.
- The private key is only used to sign requests from this machine; there is
  no passphrase support (the Console's generated keys have none).
- Tested against a local stub of the OCI API (including request-signature
  verification), not a live tenancy.
