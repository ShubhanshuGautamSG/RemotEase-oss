ALTER TABLE page_chat_sessions
ADD COLUMN context_initialized INTEGER NOT NULL DEFAULT 0
CHECK (context_initialized IN (0, 1));
