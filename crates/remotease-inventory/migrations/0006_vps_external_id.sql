-- `vps.external_id` records the provider-side server id for boxes
-- provisioned through `market.provision`, so `market.destroy` can find
-- the managed row and mark it `destroyed` after the provider-side
-- teardown. NULL for manually imported boxes.

ALTER TABLE vps ADD COLUMN external_id TEXT;
