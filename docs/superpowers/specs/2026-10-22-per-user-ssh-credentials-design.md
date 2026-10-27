# Spec: per-user SSH credentials across all flows

## Problem
Every VPS row has exactly one SSH identity (`ssh_user` + `key_ref`/
`password_ref`), resolved by `remotease-ssh::pool` and cached per
`vps_id`. Every flow that reaches a VPS — tool install/upgrade/remove
(`remotease-app-clis`), dev setup/uninstall (`remotease-app-dev`),
hardening (`remotease-app-vps`), and interactive terminal sessions
(`remotease-shell`) — runs as that single identity, almost always
`root`. There is no way to:
- Store a distinct SSH key/password for a non-root OS user on a box.
- Target a specific OS user for an action (install a tool, open a
  shell) and have it actually authenticate and run as that user.
- Do this for every discovered user on a box in one action.

This spec supersedes `2026-10-22-fleet-per-user-install-design.md`,
folding its `vps.list_users` capability and Fleet dropdown/toggle in
as pieces of this larger design.

## Goal
1. Each OS user on a managed VPS can optionally have its own SSH
   credential (key or password), stored with the same security
   guarantees as today's box-level credential.
2. Every user-facing flow that acts on a VPS (tool install/upgrade/
   remove, dev setup/uninstall, terminal sessions) can target a
   specific OS user, or "all users," and correctly authenticates/runs
   as that user — using their own credential if one is configured,
   falling back to `sudo -u <user>` via the orchestration identity
   (`vps.ssh_user`, usually root) if not.
3. `vps.harden` remains orchestration-only — hardening isn't a
   per-user action.
4. One consistent place to add/view/remove per-user credentials for a
   VPS, reused by every flow instead of duplicated per-page.

## Design

### 1. Data model — `vps_user_credentials` table
New migration in `crates/remotease-inventory/migrations/`:
```sql
CREATE TABLE vps_user_credentials (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    vps_id INTEGER NOT NULL REFERENCES vps(id) ON DELETE CASCADE,
    os_user TEXT NOT NULL,
    key_ref TEXT,
    password_ref TEXT,
    created_at TEXT NOT NULL,
    UNIQUE(vps_id, os_user)
);
```
- Exactly one of `key_ref`/`password_ref` is set per row (same
  convention as `Vps`: key wins over password if somehow both are
  set — mirrors existing `auth_material()` precedence).
- `Vps.ssh_user`/`key_ref`/`password_ref` are untouched — that remains
  "the orchestration identity." No migration of existing data; this
  table starts empty for every existing VPS.
- New `crates/remotease-inventory/src/vps_user_credentials.rs` with
  `add`, `list`, `remove` functions, mirroring the style of
  `crates/remotease-inventory/src/vps.rs`.

### 2. Secrets — reuse `remotease-secrets` as-is
No change to `remotease-secrets`. A per-user credential is sealed via
the existing `secrets.put{kind: "password"|"key", value, passphrase?}`
capability — identical call shape to what `Import.tsx` already uses
for the box-level credential. A key's unlock passphrase is consumed
once and discarded, same as today.

### 3. Credential resolution rule (the core of this spec)
New helper in `remotease-ssh`, `resolve_identity(vps_id, os_user) -> Identity`:
- `Identity::Direct { key_ref | password_ref }` if
  `vps_user_credentials` has a row for `(vps_id, os_user)`.
- `Identity::Direct` using `Vps.key_ref`/`password_ref` if
  `os_user == vps.ssh_user` (today's exact behavior, zero config
  needed).
- Otherwise `Identity::SudoFallback { via: vps.ssh_user }` — connect
  using the orchestration identity, wrap the command in
  `sudo -u <os_user> -H bash -c '<shell-escaped cmd>'`.
- If `Identity::SudoFallback` and the sudo step itself fails (non-zero
  exit before the wrapped command even runs, detected by sudo's own
  stderr pattern e.g. `"a password is required"`/`"not allowed"`),
  surface: `"no credential configured for '<os_user>' on this VPS,
  and sudo fallback via '<ssh_user>' failed: <sudo stderr>"` — always
  actionable, never a bare timeout or silent misattribution.

### 4. SSH pool — rekey by `(vps_id, os_user)`
`crates/remotease-ssh/src/pool.rs`:
- `SshPool.conns` becomes `HashMap<(i64, String), Arc<Mutex<Option<Cached>>>>`.
- `exec(vps_id, cmd)` becomes `exec(vps_id, os_user: &str, cmd)`;
  every existing call site passes `vps.ssh_user` explicitly to
  preserve today's behavior (no caller regresses).
- Each `(vps_id, os_user)` slot independently resolves its identity
  via step 3 and caches its own connection — a direct-credential user
  and a sudo-fallback user on the same box get separate live
  connections, never share one cached session.
- On auth/exec failure, drop that slot's cache only (unaffected users
  on the same box keep their cached connections).

### 5. Capability surface
- **New** `vps.list_users` (from the superseded spec) —
  `getent passwd` + filter to real login users (uid 0 or ≥1000,
  excluding nologin/false shells), sorted with `ssh_user` first.
- **New** `vps.user_credentials.add/list/remove` in
  `remotease-app-vps`, backed by step 1's table.
- **Changed**: `clis.install`/`clis.upgrade`/`clis.remove`
  (`remotease-app-clis`), `dev.setup`/`dev.uninstall`
  (`remotease-app-dev`) — each job's schema gains an optional
  `user: string`; `OpInput` gains `user: Option<String>`; the job's
  `run()` passes `input.user.as_deref().unwrap_or(&vps.ssh_user)`
  into the new `ssh.exec(vps_id, os_user, cmd)` signature. Omitting
  `user` is byte-for-byte identical to today.
- **Unchanged**: `vps.harden` — no `user` field, always runs as the
  orchestration identity.
- **Changed**: `remotease-shell` session open (`crates/remotease-shell/src/lib.rs`)
  gains an optional `os_user` on session creation, resolved the same
  way; a session connects directly as that user when a credential
  exists, or opens as the orchestration identity and immediately
  issues `sudo -u <user> -i` as the shell's entry command when
  falling back.

### 6. "All users" fan-out
Same as the superseded spec: no new job type. The frontend fans out
one API call per user returned by `vps.list_users` when "all users" is
toggled on. Each call is independently tracked in the existing job
list (per-user success/failure visible there).

### 7. UI — dedicated "Users" panel per VPS
New component (e.g. `ui/src/pages/VpsUsers.tsx` or a section within
the existing VM detail view) reached from Fleet:
- Lists OS users from `vps.list_users`.
- Per user, shows credential status: "orchestration (root)" /
  "sudo fallback" / "own credential configured".
- "Add credential" action reuses the exact `secrets.put` + key/
  password/passphrase form already built for `Import.tsx` (extract
  that form into a shared component, e.g.
  `ui/src/components/SshCredentialForm.tsx`, used by both
  `Import.tsx` (box-level) and the new Users panel (per-user)).
- "Remove credential" reverts that user to sudo-fallback.
- This panel is the single source of truth; every other flow's user
  picker (Fleet install, dev setup, terminal) just lists users from
  `vps.list_users` and shows their resolution mode inline (small
  badge: "direct" vs "via sudo") — no separate credential-entry UI
  duplicated per page.

### 8. Frontend flows gaining an "as user" picker
- `ui/src/pages/Fleet.tsx` — install/upgrade/remove gain the user
  dropdown + "all users" toggle (as in the superseded spec), each
  option annotated with its resolution-mode badge from step 7.
- Dev setup/uninstall UI (wherever that lives today, e.g.
  `ui/src/pages/Dev.tsx`) — same dropdown/toggle pattern.
- Terminal page (`ui/src/pages/Terminal.tsx`) — a user picker when
  opening a new session; defaults to the orchestration identity.
- `ui/src/api.ts` — `listUsers(vpsId)`, `addUserCredential(vpsId, osUser, ...)`,
  `listUserCredentials(vpsId)`, `removeUserCredential(vpsId, osUser)`;
  extend `clisInstall/Upgrade/Remove`, dev setup/uninstall, and
  terminal-session-open calls to accept an optional `user`.

## Scope
- New table + inventory module: `vps_user_credentials`.
- `remotease-ssh::pool` — rekey cache, resolution rule, `exec` sig
  change (and every existing call site updated to pass `ssh_user`).
- New capabilities: `vps.list_users`, `vps.user_credentials.add/list/remove`.
- `user` field added to: `clis.install`, `clis.upgrade`, `clis.remove`,
  `dev.setup`, `dev.uninstall`, terminal session open.
- New shared `SshCredentialForm` component; new Users panel; user
  pickers added to Fleet, Dev, Terminal pages.

## Out of scope
- `vps.harden` stays orchestration-only.
- Creating/removing OS users themselves (`useradd`/`userdel`) — this
  only manages *credentials* for users that already exist on the box.
- Per-user audit logging beyond what the existing job log already
  captures (which `user` a job ran as is visible in its job record —
  no new logging subsystem).
- Rotating/expiring credentials automatically — add/remove only.
- Migrating any existing box-level credential into the new table —
  the orchestration identity path (step 3's second bullet) makes this
  unnecessary; every existing VPS keeps working unchanged with zero
  rows in `vps_user_credentials`.

## Definition of done
- `vps_user_credentials` migration applies cleanly; `add`/`list`/
  `remove` round-trip in an inventory unit test.
- `resolve_identity` unit tests cover: user == ssh_user (orchestration
  path), user has own row (direct path), user has neither (sudo
  fallback path), sudo fallback failure produces the actionable error
  string from step 3.
- `ssh::pool::exec(vps_id, os_user, cmd)` — connections for two
  different `os_user`s on the same `vps_id` are cached independently;
  dropping one on failure doesn't evict the other (integration test
  using the existing pool test harness).
- `clis.install` with `user: "alice"` and a configured credential for
  alice connects directly as alice (no sudo wrapper in the executed
  command); with no credential for alice it wraps in
  `sudo -u alice -H bash -c '...'`; omitting `user` entirely behaves
  exactly as today — all three covered by integration tests in
  `remotease-app-clis`'s existing test suite.
- `dev.setup`/`dev.uninstall` get the same `user` field and pass the
  same three-case test pattern.
- Terminal session open with `os_user` set resolves the same way;
  manual verification opening a session as a configured-credential
  user and as a sudo-fallback user, confirming `whoami` in each shell
  matches the requested user.
- Fleet, Dev, and Terminal pages show a user picker populated from
  `vps.list_users`, each option annotated direct/sudo-fallback; a new
  Users panel lets you add/remove a per-user credential and see it
  reflected immediately in those pickers.
- `cargo test --workspace --offline` and the UI test suite pass.

[x] Approved by user
