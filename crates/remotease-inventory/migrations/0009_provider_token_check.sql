-- M12 provider token validation: `provider_links.token_check` records the
-- outcome of the save-time `check_token` call — 'ok' (provider verified),
-- 'pending' (provider unreachable, token unproven), 'rejected' (refused;
-- never persisted by provider.link today but kept in the domain for
-- recheck tooling). Rows linked before this migration all passed the old
-- hard-fail validation, so 'ok' is the correct backfill.

ALTER TABLE provider_links
    ADD COLUMN token_check TEXT NOT NULL DEFAULT 'ok'
    CHECK (token_check IN ('ok', 'pending', 'rejected'));
