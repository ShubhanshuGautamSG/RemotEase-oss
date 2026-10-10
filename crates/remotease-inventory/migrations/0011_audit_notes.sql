-- Operator activity notes: one plain-English summary per finished task,
-- written by the agent (`audit.note`) next to the hash-only `audit` rows.
-- `job_ids` is a JSON array of jobs the same actor submitted; the store
-- drops ids that do not exist or belong to someone else.
CREATE TABLE audit_notes (
    id      INTEGER PRIMARY KEY,
    ts      INTEGER NOT NULL,
    actor   TEXT    NOT NULL,
    summary TEXT    NOT NULL,
    job_ids TEXT    NOT NULL DEFAULT '[]',
    outcome TEXT    NOT NULL CHECK (outcome IN ('done', 'partial', 'blocked'))
);

CREATE INDEX audit_notes_actor ON audit_notes (actor, id);
