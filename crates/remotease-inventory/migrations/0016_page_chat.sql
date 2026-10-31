CREATE TABLE page_chat_sessions (
    page_key          TEXT    PRIMARY KEY,
    claude_session_id TEXT    NOT NULL UNIQUE,
    workspace         TEXT    NOT NULL UNIQUE,
    created_at        INTEGER NOT NULL,
    updated_at        INTEGER NOT NULL
);

CREATE TABLE page_chat_messages (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    page_key   TEXT    NOT NULL,
    turn_id    TEXT    NOT NULL,
    role       TEXT    NOT NULL CHECK (role IN ('user', 'assistant')),
    attempt    INTEGER NOT NULL,
    content    TEXT    NOT NULL,
    state      TEXT    NOT NULL CHECK (state IN ('streaming', 'complete', 'interrupted', 'failed')),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE (page_key, turn_id, role, attempt),
    CHECK ((role = 'user' AND attempt = 0 AND state = 'complete')
        OR (role = 'assistant' AND attempt > 0))
);

CREATE INDEX page_chat_messages_ordered ON page_chat_messages (page_key, id);
