-- M8 plugin consent (spec: trust-on-first-use plus upgrade re-consent).
-- A row means a human approved this plugin's `required_caps` for exactly
-- these wasm bytes: `(plugin_id, wasm_sha256)` is the trust key, so a
-- changed `.wasm` — even under the same id and version — no longer
-- matches and the plugin falls back to unconsented. `caps_json` is the
-- required_caps list as granted; `granted_at` unix seconds; `granted_by`
-- the actor string (`human` or `agent:<id>` — agents can only ever be the
-- recorder's input, since `plugin.consent` is human_only).

-- `revoked` marks a tombstone: a human withdrew consent — including for
-- plugins whose empty required_caps never needed a row — and the gate
-- denies activation until a fresh grant clears it. A tombstone's other
-- columns are placeholders ('' / '[]' when no grant ever existed);
-- `granted_at`/`granted_by` then record the revocation itself.

CREATE TABLE IF NOT EXISTS plugin_consents (
    plugin_id TEXT PRIMARY KEY,
    wasm_sha256 TEXT NOT NULL,
    caps_json TEXT NOT NULL,
    granted_at INTEGER NOT NULL,
    granted_by TEXT NOT NULL,
    revoked INTEGER NOT NULL DEFAULT 0
);
