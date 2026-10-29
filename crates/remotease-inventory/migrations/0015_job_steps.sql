-- jobs.steps_json holds the structured per-step status array
-- (JobRun::step), the durable half of the live `step` WS event — same
-- read-after-restart guarantee the `checkpoint` column already has.
ALTER TABLE jobs ADD COLUMN steps_json TEXT;
