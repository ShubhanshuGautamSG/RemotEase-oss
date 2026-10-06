-- M14 T3 provider token-check state: `provider.link` verifies the token
-- against the provider API at save time. A rejected token (401/403) is
-- refused outright, but an unreachable provider must not block linking
-- — the row records the verdict so the Providers page can badge it:
-- 'ok' (validated), 'pending' (inconclusive — ops may still fail),
-- 'rejected' (a previously-linked token later failed). Existing links
-- predate the check, so they migrate in as 'pending'.

ALTER TABLE provider_links
    ADD COLUMN token_check TEXT NOT NULL DEFAULT 'pending'
    CHECK (token_check IN ('ok', 'pending', 'rejected'));
