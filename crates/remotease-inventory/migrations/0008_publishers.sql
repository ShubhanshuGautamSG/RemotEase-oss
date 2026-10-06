-- M9 T2 verified publishers: the public-key trust root for plugin
-- signatures. A row means a human added `name`'s ed25519 verifying key
-- (`pubkey` = base64 of the 32-byte key); a `<name>.wasm.sig` sidecar
-- verifies only against a trusted publisher's key. `added_by` records
-- the actor string (the CLI runs as the local human), `added_at` unix
-- seconds.

CREATE TABLE IF NOT EXISTS publishers (
    name TEXT PRIMARY KEY,
    pubkey TEXT NOT NULL,
    added_by TEXT,
    added_at INTEGER
);
