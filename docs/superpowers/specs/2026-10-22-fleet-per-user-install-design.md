> **Superseded** by `docs/superpowers/specs/2026-10-22-per-user-ssh-credentials-design.md`,
> which expands this into full per-user SSH credentials across all flows.
> Kept for history; do not implement from this file.

# Spec: install CLI tools for a chosen VPS user, or for all users at once

## Problem
The Fleet page's tool install/upgrade/remove actions always run as the
VPS's single configured SSH login user (`vps.ssh_user`, often `root`),
because `remotease-ssh`'s `exec` capability has no concept of a target
user — it just opens the SSH connection and runs the command as
whoever logged in. There's no way to install a tool into a different
OS user's home directory on the same box, and no way to install for
every user on the box in one action.

## Goal
From the Fleet page, for a given VM:
1. Pick which existing OS user a tool install targets (default:
   current `ssh_user`, e.g. root).
2. Flip a toggle to install that tool for **all** discovered users on
   the box in one action, instead of picking one.

## Design

### 1. User discovery — `vps.list_users` capability
New read capability (new file `crates/apps/remotease-app-vps/src/list_users.rs`,
registered alongside existing vps capabilities) that:
- `ssh.exec`'s `getent passwd` on the target VPS.
- Parses lines `name:x:uid:gid:...:home:shell`.
- Filters to real login users: `uid == 0` (root) or `uid >= 1000`,
  and `shell` not in `{"/usr/sbin/nologin", "/bin/false", "/sbin/nologin"}`.
- Returns `Vec<{ name: String, home: String }>` sorted with the
  current `vps.ssh_user` first, then alphabetically.
- No caching — called on demand when the Fleet page's user dropdown
  for a VM is opened (same pattern as other on-demand probes like
  `ssh.probe`).

### 2. Exec-as-user — extend `ssh.exec`
`crates/remotease-ssh/src/pool.rs`'s `exec(vps_id, cmd)` gains an
optional `run_as: Option<&str>` parameter:
- `None` or `run_as == Some(vps.ssh_user)` → behaves exactly as today
  (no wrapping).
- `Some(user)` where `user != vps.ssh_user` → wraps the command as
  `sudo -u <user> -H bash -c '<cmd, shell-escaped>'` before sending it
  over the existing connection. No new credential lookup — relies on
  the existing `ssh_user` having sudo rights to the target user, which
  is documented as a precondition (see Out of scope).
- A `sudo` failure (e.g. `sudo: a password is required` /
  non-zero exit from the auth step) surfaces as a normal command
  failure with sudo's stderr intact — no special-casing beyond what
  `clip`'s tail-truncation (already fixed) already provides.

### 3. Thread `user` through the install/upgrade/remove jobs
`crates/apps/remotease-app-clis`:
- `core.rs`'s `tool_op` schema gains an optional `user: { type: "string" }`
  property (schema keeps `additionalProperties: false`, just adds the
  field). `OpInput` gains `user: Option<String>`.
- `install.rs` / `upgrade.rs` / `remove.rs`'s job `run()` passes
  `input.user.as_deref()` through to the `exec` helper's new `run_as`
  parameter, and the install scripts in `core.rs` resolve `$HOME` as
  normal (now the *target* user's home, since the command is already
  wrapped via `sudo -u`) — no change needed to the generated shell
  script bodies, since `sudo -u <user> -H bash -c '...'` already makes
  `$HOME` resolve correctly inside the wrapped command.
- When `user` is omitted, behavior is byte-for-byte identical to
  today (installs for `ssh_user`).

### 4. "All users" fan-out
No new job type. The Fleet page, when the "all users" toggle is on,
calls the existing `clisInstall` (etc.) API once per discovered user
from step 1, producing one job per user — reusing the existing job
list UI to show per-user success/failure, matching how multi-target
actions already read in the Activity/Jobs view.

### 5. Frontend — `ui/src/pages/Fleet.tsx`
- On selecting a VM (or opening its tool panel), call a new
  `api.listUsers(vps_id)` → populates a `<select>` of users, defaulting
  to the VM's `ssh_user`.
- A toggle ("Install for all users") next to the install controls:
  - OFF (default): install/upgrade/remove calls include `user: selectedUser`.
  - ON: dropdown is disabled; install/upgrade/remove fan out to every
    discovered user as in §4.
- `ui/src/api.ts`: add `listUsers(vpsId)` calling `vps.list_users`;
  extend `clisInstall`/`clisUpgrade`/`clisRemove` signatures to accept
  an optional `user` param forwarded into the `invoke` payload.

## Scope
- New capability: `vps.list_users` (`remotease-app-vps`).
- `remotease-ssh::pool::exec` — add optional `run_as` param.
- `remotease-app-clis`: schema/`OpInput`/job `run()` for install,
  upgrade, remove — thread `user` through.
- `ui/src/pages/Fleet.tsx`, `ui/src/api.ts` — user dropdown, all-users
  toggle, API plumbing.

## Out of scope
- New credential management for per-user SSH identities — this spec
  assumes the existing `ssh_user` has (or the box is configured with)
  passwordless `sudo -u <other-user>` rights; no UI or storage for
  per-user passwords/keys is added.
- Enumerating/filtering users for `clis.list` (the "what's installed"
  view) — only install/upgrade/remove gain the `user` param in this
  pass.
- Changing `vps.harden` or `dev.setup`/`dev.uninstall` — only the
  three `clis.*` tool-lifecycle jobs are touched.
- Persisting the selected user per VM across sessions — selection
  resets to `ssh_user` on reload.

## Definition of done
- `vps.list_users` returns real OS users (root + uid≥1000, excluding
  nologin shells) for a VPS, with a unit test covering the
  `getent passwd` parsing/filtering logic on representative fixture
  lines (system user, nologin user, two real users).
- `ssh::pool::exec` with `run_as: Some("alice")` where `alice != ssh_user`
  wraps the command in `sudo -u alice -H bash -c '...'`; with
  `run_as: None` or `run_as: Some(ssh_user)` the command is sent
  unwrapped — covered by a unit test on the wrapping logic.
- `clis.install` (and upgrade/remove) accept an optional `user` field;
  omitting it preserves today's behavior exactly; passing a different
  user installs into that user's `$HOME` (e.g. `/home/alice/.local/bin`
  not `/root/.local/bin`) — covered by an integration test using the
  existing job-harness pattern in `remotease-app-clis`'s test suite.
- Fleet page shows a user dropdown (defaulting to `ssh_user`) and an
  "install for all users" toggle; toggling it on and installing a tool
  issues one `clis.install` call per discovered user.
- `cargo test --workspace --offline` and the UI test suite
  (`ui/src/ui/buttonTooltips.test.ts` and friends) pass.

[ ] Approved by user
