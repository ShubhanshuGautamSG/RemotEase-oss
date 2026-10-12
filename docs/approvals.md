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

### Open the app on localhost

WebAuthn does not allow IP addresses as a site, so passkeys work only at
`http://localhost:7480` (not `http://127.0.0.1:7480`). `serve` prints the
localhost URL, the desktop app opens it, and the Jobs page links to it if you
are on the IP.

### Enrolment is trust-on-first-use

Until the first passkey exists, anything with the token could enrol one.
Add yours right after installing.

## What this does not cover

A program running as your user with its own shell can also read the secrets
store's master key and your SSH keys directly, bypassing Remotease entirely.
Passkeys protect everything that goes **through Remotease** (API, CLI, MCP,
a leaked token). For agents you don't trust with your user account, use
Claude Code in operator mode, which is locked to Remotease tools with no
shell, or run the agent under OS-level sandboxing.
