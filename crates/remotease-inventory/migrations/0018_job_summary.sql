-- A one-line human description of what the job does ("Harden box web-1"),
-- recorded at submit time. Raw inputs are never stored, so the handler
-- composes this from the validated input and the box name it already looked up.
ALTER TABLE jobs ADD COLUMN summary TEXT;
