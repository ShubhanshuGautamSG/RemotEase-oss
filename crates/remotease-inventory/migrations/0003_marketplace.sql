-- M3 marketplace tables (spec §12). `provider_links` maps a provider id to the
-- opaque `token:*` SecretRef holding its API token — secret material itself
-- never appears here. `market_plans` caches ProviderPlan JSON rows; source is
-- 'curated' (bundled catalog baseline, never wiped by sync) or 'live' (synced
-- rows, replaced wholesale per provider by clear_live_plans).
-- Timestamps are unix seconds stored as TEXT per the plan's schema.

CREATE TABLE IF NOT EXISTS provider_links (
    provider TEXT PRIMARY KEY,
    token_ref TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS market_plans (
    provider TEXT NOT NULL,
    plan_id TEXT NOT NULL,
    json TEXT NOT NULL,
    source TEXT NOT NULL CHECK (source IN ('curated', 'live')),
    fetched_at TEXT NOT NULL,
    PRIMARY KEY (provider, plan_id)
);
