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
remotease --print-token          # prints the bearer session token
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
