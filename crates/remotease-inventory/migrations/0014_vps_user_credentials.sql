-- Per-OS-user SSH credential overrides. A VPS with no row here for a
-- given os_user falls back to the box-level ssh_user/key_ref/password_ref
-- via sudo -u <os_user> at the ssh-pool layer.
CREATE TABLE vps_user_credentials (
    id           INTEGER PRIMARY KEY,
    vps_id       INTEGER NOT NULL REFERENCES vps(id) ON DELETE CASCADE,
    os_user      TEXT    NOT NULL,
    key_ref      TEXT,
    password_ref TEXT,
    created_at   INTEGER NOT NULL,
    UNIQUE (vps_id, os_user)
);
