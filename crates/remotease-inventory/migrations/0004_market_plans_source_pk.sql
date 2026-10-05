-- Widen `market_plans`' key to (provider, plan_id, source): a live row may
-- shadow a curated row for the same plan without deleting it, so a sync
-- that drops the plan (or a failed replace) can never erase the bundled
-- curated fallback. Readers dedupe on (provider, plan_id) preferring live.

CREATE TABLE IF NOT EXISTS market_plans_v2 (
    provider TEXT NOT NULL,
    plan_id TEXT NOT NULL,
    json TEXT NOT NULL,
    source TEXT NOT NULL CHECK (source IN ('curated', 'live')),
    fetched_at TEXT NOT NULL,
    PRIMARY KEY (provider, plan_id, source)
);

INSERT INTO market_plans_v2 (provider, plan_id, json, source, fetched_at)
    SELECT provider, plan_id, json, source, fetched_at FROM market_plans;

DROP TABLE market_plans;
ALTER TABLE market_plans_v2 RENAME TO market_plans;
