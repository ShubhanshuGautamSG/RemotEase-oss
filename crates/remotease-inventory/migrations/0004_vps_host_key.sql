-- Store the server's host public key in OpenSSH authorized-keys form
-- (`<algo> <base64>`) alongside the pinned fingerprint. The fp proves the
-- key is unchanged for russh; the key line is what an external `ssh`
-- child needs for a strict UserKnownHostsFile.
ALTER TABLE vps ADD COLUMN host_key TEXT;
