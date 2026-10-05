-- jobs.input_hash mirrors the audit row's hash for the invoke that
-- submitted the job, so a job row can be correlated with its audit entry
-- without storing raw inputs.
ALTER TABLE jobs ADD COLUMN input_hash TEXT;
