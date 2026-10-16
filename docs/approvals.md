# Approvals and passkeys

Destructive steps (for example `vps.harden`'s `lockout`, or deleting a cloud
server) run as durable jobs that **park** until a person approves them.
This page explains who can approve and how to make sure it is only you.

## Without a passkey

Approval is `POST /api/jobs/{id}/approve` with the session token. Anything
that holds the token can approve, and the token sits in
`~/.remotease/config.json`, readable by any program running as your user.
That includes agent CLIs that keep their own shell (Devin, Codex, Gemini,
Aider) in operator mode. The Jobs page shows **Not protected** in this state.

## With a passkey (recommended)

On the **Jobs** page, under **Approval passkey**, choose **Add passkey** and
confirm with Touch ID, Windows Hello or a security key. From then on:

- **Approving needs a passkey tap.** The UI asks for a single-use challenge
  bound to that job, the authenticator signs it, and the server verifies the
  signature, origin, site (RP ID), user-presence and user-verification
  flags, and the signature counter.
- **The token alone is refused** with `403 passkey_required`, and the job
  stays parked.
- **`remotease jobs approve`** tells you to approve in the browser, and
  `remotease --local` refuses to approve. A terminal can't produce a passkey
  signature, which is the point.
- **Adding or removing a passkey needs an existing passkey,** so nothing can
  quietly enrol its own software key.

The private key never leaves the authenticator; Remotease stores only the
public key (`passkeys` table). Verification is pure Rust (ES256 and EdDSA)
in `crates/remotease-web/src/webauthn.rs`.

### The same gate covers backup and token rotation

Downloading a backup and rotating the session token from the app also need
a passkey tap once one is enrolled, so a token-only caller can neither copy
your inventory nor lock you out. (`remotease backup` / `token rotate` on the
machine itself work on files you already own.)

### Open the app on localhost

WebAuthn does not allow IP addresses as a site, so passkeys work only at
`http://localhost:7480` (not `http://127.0.0.1:7480`). `serve` prints the
localhost URL, the desktop app opens it, and the Jobs page links to it if you
are on the IP.

### Enrolment is trust-on-first-use

Until the first passkey exists, anything with the token could enrol one.
Add yours right after installing.

## What this does not cover

Passkeys protect everything that goes **through** Remotease: API, CLI, MCP,
a leaked token. Separately, on Linux, operator shells run agent CLIs in a
**filesystem sandbox** (Landlock): the CLI and everything it starts cannot
read `~/.remotease` (token, `secrets.key`, sealed store, managed keys),
`~/.ssh`, `~/.gnupg`, your keyring files or `~/.password-store`. The
Terminal shows **Sandboxed** when it is on. Still not covered:

- **Unix sockets (D-Bus keyring, ssh-agent, gpg-agent).** Landlock before
  ABI 9 (newer than Linux 6.8) cannot stop `connect()` to a socket path —
  tested: a sandboxed process connects to a socket inside the denied
  `~/.remotease`. The agent is not *handed* `DBUS_SESSION_BUS_ADDRESS`,
  `SSH_AUTH_SOCK` or the gpg/keyring variables, but one that guesses
  `/run/user/<uid>/bus` can still ask your keyring for the master key (when
  it lives there instead of in `secrets.key`) or use your ssh-agent. Keep
  the master key in `secrets.key` (`REMOTEASE_SECRETS_BACKEND=file`) if you
  run untrusted agents.
- **The network.** The agent can reach anything your machine can.
- **macOS, Windows and old kernels** (before Linux 5.13) have no
  sandbox; the Terminal then says **Not sandboxed**.

For agents you don't trust at all, use Claude Code in operator mode, which
is locked to Remotease tools with no shell.
