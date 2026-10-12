-- Passkeys (WebAuthn credentials) that gate destructive-job approval.
-- Once at least one row exists, POST /api/jobs/{id}/approve requires a
-- fresh assertion from one of these keys. Only public keys are stored:
-- the private half never leaves the authenticator, which is the point.
CREATE TABLE passkeys (
    id            INTEGER PRIMARY KEY,
    credential_id BLOB    NOT NULL UNIQUE,
    cose_key      BLOB    NOT NULL,
    algorithm     INTEGER NOT NULL,
    sign_count    INTEGER NOT NULL DEFAULT 0,
    label         TEXT    NOT NULL,
    created_at    INTEGER NOT NULL,
    last_used_at  INTEGER
);
