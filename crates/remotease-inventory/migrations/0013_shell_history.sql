-- Shells started from Remotease: setup metadata only (never terminal
-- output) so the UI can offer "reopen" after the PTY itself is gone.
CREATE TABLE shell_history (
    id             INTEGER PRIMARY KEY,
    name           TEXT    NOT NULL,
    cli            TEXT    NOT NULL,
    cwd            TEXT,
    vps_id         INTEGER,
    operator       INTEGER NOT NULL DEFAULT 0,
    created_at     INTEGER NOT NULL,
    last_opened_at INTEGER NOT NULL,
    ended_at       INTEGER
);
CREATE INDEX shell_history_recent ON shell_history (last_opened_at DESC, id DESC);
