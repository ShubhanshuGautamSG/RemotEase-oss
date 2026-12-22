# Security policy

## Reporting a vulnerability

Please **do not open a public issue** for security problems. Use GitHub's
private reporting instead: **Security → Report a vulnerability** on this
repository (<https://github.com/ShubhanshuGautamSG/RemotEase-oss/security/advisories/new>).

Include the version (`remotease version`), your OS, and steps to reproduce.
We aim to acknowledge reports within a few days and will credit you in the
fix unless you prefer otherwise.

## Supported versions

Only the latest release receives security fixes.

## Security model in brief

- `remotease serve` binds **loopback only** (`127.0.0.1:7480`) and refuses a
  non-loopback bind. Every API call and WebSocket needs the session token in
  `<data-dir>/config.json`; treat that file like a password.
- Secrets (provider tokens, SSH keys) are encrypted at rest; the master key
  lives in the OS keychain or `<data-dir>/secrets.key` (mode 0600).
- Destructive jobs stop at a human approval step that agents cannot grant.
- Plugins run in a Wasm sandbox and need explicit consent for any capability.
- No telemetry is sent anywhere (see [docs/telemetry.md](docs/telemetry.md)).
- Some app flows run vendor installers **on your remote boxes** (for example
  the herdr plugin downloads `releases.herdr.dev/core/install.sh` there). Those
  scripts are not signature-verified by Remotease; only enable what you trust.

Anyone who can read your data directory or reach the loopback port as your
user can control your fleet; Remotease does not defend against a compromised
local account.
