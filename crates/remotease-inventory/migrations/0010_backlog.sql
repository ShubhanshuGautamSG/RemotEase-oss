-- Operator backlog: "Remotease can't do this yet" suggestions recorded by
-- an agent (or a human) so the user can export them for the dev team.
--
-- `title` is unique case-insensitively: a repeat suggestion bumps `seen`
-- instead of adding a duplicate row. Text columns are length-capped and
-- control-character-stripped by the store before they get here; agent
-- output is untrusted data.
CREATE TABLE backlog (
    id          INTEGER PRIMARY KEY,
    ts          INTEGER NOT NULL,
    session     TEXT    NOT NULL,
    title       TEXT    NOT NULL UNIQUE COLLATE NOCASE,
    goal        TEXT    NOT NULL,
    why_missing TEXT    NOT NULL,
    tried       TEXT    NOT NULL DEFAULT '[]',
    priority    TEXT    CHECK (priority IN ('low', 'medium', 'high')),
    status      TEXT    NOT NULL DEFAULT 'open'
                CHECK (status IN ('open', 'exported', 'done', 'wontfix')),
    note        TEXT,
    seen        INTEGER NOT NULL DEFAULT 1
);

CREATE INDEX backlog_status ON backlog (status, id);
