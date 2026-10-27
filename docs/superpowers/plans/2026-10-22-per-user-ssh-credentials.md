# Per-user SSH credentials — Implementation Plan

**Goal:** let any OS user on a managed VPS have its own SSH credential, resolved with a sudo-fallback via the orchestration identity when none is configured, across every VPS-touching flow.
**Architecture:** new `vps_user_credentials` table + inventory CRUD; `remotease-ssh::pool` gains `resolve_identity(vps_id, os_user)` and is rekeyed from `vps_id` to `(vps_id, os_user)`; new `vps.list_users`/`vps.user_credentials.*` capabilities; `clis.install/upgrade/remove` and `dev.setup/uninstall` gain an optional `user` field; Fleet/Dev/Terminal UI get a user picker + Users panel.
**Tech stack:** Rust (sqlx/sqlite, russh), React/TypeScript.
**Spec:** `docs/superpowers/specs/2026-10-22-per-user-ssh-credentials-design.md`
**Global constraints:**
- Omitting `user` anywhere must be byte-for-byte identical to current behavior.
- `vps.harden` is untouched — orchestration-only, no `user` field ever.
- No migration of existing VPS credentials — `vps_user_credentials` starts empty; the orchestration-identity path covers every existing box with zero config.
- Sudo-fallback failures must surface actionable stderr, never a bare timeout.

---

## Tasks

### Task 1 — RED: `vps_user_credentials` migration + inventory CRUD (failing test)
Files:
- Create `crates/remotease-inventory/migrations/0014_vps_user_credentials.sql`:
```sql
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
    UNIQUE(vps_id, os_user)
);
```
- Create `crates/remotease-inventory/src/vps_user_credentials.rs`:
```rust
//! Per-OS-user SSH credential overrides for a VPS. A VPS always has a
//! box-level identity (`Vps.ssh_user`/`key_ref`/`password_ref`); rows here
//! let a *different* OS user authenticate directly instead of via sudo.

use sqlx::Row;
use sqlx::sqlite::SqliteRow;

use remotease_secrets::SecretRef;

use crate::{Inventory, InventoryError, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VpsUserCredential {
    pub id: i64,
    pub vps_id: i64,
    pub os_user: String,
    pub key_ref: Option<SecretRef>,
    pub password_ref: Option<SecretRef>,
    pub created_at: i64,
}

fn row_to_cred(row: &SqliteRow) -> VpsUserCredential {
    let opt_ref =
        |col: &str| -> Option<SecretRef> { row.get::<Option<String>, _>(col).map(SecretRef) };
    VpsUserCredential {
        id: row.get("id"),
        vps_id: row.get("vps_id"),
        os_user: row.get("os_user"),
        key_ref: opt_ref("key_ref"),
        password_ref: opt_ref("password_ref"),
        created_at: row.get("created_at"),
    }
}

const COLS: &str = "id, vps_id, os_user, key_ref, password_ref, created_at";

impl Inventory {
    /// Insert or replace the credential for `(vps_id, os_user)`.
    pub async fn put_user_credential(
        &self,
        vps_id: i64,
        os_user: &str,
        key_ref: Option<&SecretRef>,
        password_ref: Option<&SecretRef>,
    ) -> Result<VpsUserCredential> {
        self.get_vps(vps_id).await?; // 404s if the VPS doesn't exist
        let now = crate::vps::now_unix();
        let row = sqlx::query(
            "INSERT INTO vps_user_credentials (vps_id, os_user, key_ref, password_ref, created_at)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(vps_id, os_user) DO UPDATE SET
                key_ref = excluded.key_ref,
                password_ref = excluded.password_ref,
                created_at = excluded.created_at
             RETURNING id, vps_id, os_user, key_ref, password_ref, created_at",
        )
        .bind(vps_id)
        .bind(os_user)
        .bind(key_ref.map(|r| r.0.clone()))
        .bind(password_ref.map(|r| r.0.clone()))
        .bind(now)
        .fetch_one(self.pool())
        .await?;
        Ok(row_to_cred(&row))
    }

    pub async fn list_user_credentials(&self, vps_id: i64) -> Result<Vec<VpsUserCredential>> {
        let rows = sqlx::query(&format!(
            "SELECT {COLS} FROM vps_user_credentials WHERE vps_id = ? ORDER BY os_user"
        ))
        .bind(vps_id)
        .fetch_all(self.pool())
        .await?;
        Ok(rows.iter().map(row_to_cred).collect())
    }

    pub async fn get_user_credential(
        &self,
        vps_id: i64,
        os_user: &str,
    ) -> Result<Option<VpsUserCredential>> {
        let row = sqlx::query(&format!(
            "SELECT {COLS} FROM vps_user_credentials WHERE vps_id = ? AND os_user = ?"
        ))
        .bind(vps_id)
        .bind(os_user)
        .fetch_optional(self.pool())
        .await?;
        Ok(row.map(|r| row_to_cred(&r)))
    }

    pub async fn remove_user_credential(&self, vps_id: i64, os_user: &str) -> Result<()> {
        let n = sqlx::query("DELETE FROM vps_user_credentials WHERE vps_id = ? AND os_user = ?")
            .bind(vps_id)
            .bind(os_user)
            .execute(self.pool())
            .await?
            .rows_affected();
        if n == 0 {
            return Err(InventoryError::NotFound(vps_id));
        }
        Ok(())
    }
}
```
- Make `now_unix` in `crates/remotease-inventory/src/vps.rs` `pub(crate)` instead of private (it's currently a free fn — add `pub(crate)` to its `fn now_unix()` signature).
- Register the module in `crates/remotease-inventory/src/lib.rs`: add `mod vps_user_credentials;` near `mod vps;` and `pub use vps_user_credentials::VpsUserCredential;` near the other `pub use`s.
- Create `crates/remotease-inventory/tests/vps_user_credentials.rs`:
```rust
use remotease_inventory::{Inventory, NewVps};
use remotease_secrets::SecretRef;
use std::net::IpAddr;

async fn seed_vps(inv: &Inventory) -> i64 {
    inv.add_vps(NewVps {
        name: "box1".into(),
        provider: None,
        ip: "10.0.0.1".parse::<IpAddr>().unwrap(),
        ssh_port: 22,
        ssh_user: "root".into(),
        key_ref: None,
        password_ref: None,
        external_id: None,
    })
    .await
    .unwrap()
    .id
}

#[tokio::test]
async fn put_list_remove_round_trips() {
    let inv = Inventory::open_in_memory().await.unwrap();
    let vps_id = seed_vps(&inv).await;

    assert!(inv.get_user_credential(vps_id, "alice").await.unwrap().is_none());

    let cred = inv
        .put_user_credential(vps_id, "alice", Some(&SecretRef("key:abc".into())), None)
        .await
        .unwrap();
    assert_eq!(cred.os_user, "alice");
    assert_eq!(cred.key_ref, Some(SecretRef("key:abc".into())));

    let listed = inv.list_user_credentials(vps_id).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].os_user, "alice");

    inv.remove_user_credential(vps_id, "alice").await.unwrap();
    assert!(inv.get_user_credential(vps_id, "alice").await.unwrap().is_none());
}

#[tokio::test]
async fn put_is_idempotent_upsert() {
    let inv = Inventory::open_in_memory().await.unwrap();
    let vps_id = seed_vps(&inv).await;

    inv.put_user_credential(vps_id, "bob", Some(&SecretRef("key:v1".into())), None)
        .await
        .unwrap();
    inv.put_user_credential(vps_id, "bob", None, Some(&SecretRef("password:v2".into())))
        .await
        .unwrap();

    let listed = inv.list_user_credentials(vps_id).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].key_ref, None);
    assert_eq!(listed[0].password_ref, Some(SecretRef("password:v2".into())));
}
```
(Check `Inventory::open_in_memory` exists — grep `crates/remotease-inventory/tests/*.rs` for the helper other test files use to open a migrated in-memory DB; use that exact constructor name/pattern instead if different.)

Verify: `cargo test -p remotease-inventory --test vps_user_credentials` — fails to compile (module doesn't exist yet).

### Task 2 — GREEN: make Task 1 compile and pass
Apply exactly the file contents from Task 1 (they weren't written yet — Task 1 is the RED description; this task is writing them for real) plus whatever adjustment `now_unix` visibility needs.
Verify: `cargo test -p remotease-inventory --test vps_user_credentials` — both tests pass.
Success: 2 passed, 0 failed.

### Task 3 — RED: `resolve_identity` + rekeyed pool (failing test)
File: `crates/remotease-ssh/src/pool.rs`
- Add to `AuthMaterial`'s call site an `Identity` enum:
```rust
enum Identity {
    Direct(AuthMaterial),
    SudoFallback { via: String, material: AuthMaterial },
}
```
- Add `async fn resolve_identity(&self, vps: &Vps, os_user: &str) -> Result<Identity, SshError>`:
  - If `os_user == vps.ssh_user`: `Identity::Direct(self.auth_material(vps)?)`.
  - Else, look up `self.inventory.get_user_credential(vps.id, os_user).await?`; if `Some(cred)`, resolve key_ref/password_ref from `cred` (key wins) into `Identity::Direct`.
  - Else `Identity::SudoFallback { via: vps.ssh_user.clone(), material: self.auth_material(vps)? }`.
- Change `conns: Mutex<HashMap<i64, ...>>` to `Mutex<HashMap<(i64, String), ...>>`.
- Change `exec(&self, vps_id: i64, cmd: &str)` to `exec(&self, vps_id: i64, os_user: &str, cmd: &str)`. Inside: resolve `Identity` for `os_user`; if `SudoFallback`, wrap `cmd` as `format!("sudo -u {} -H bash -c {}", shell_quote(os_user), shell_quote(cmd))` (add a small `fn shell_quote(s: &str) -> String` using single-quote escaping: wrap in `'...'`, replace each `'` with `'\''`); connect using the resolved material instead of always calling `self.auth_material(vps)`.
- Update every existing caller of `pool.exec(vps_id, cmd)` across the workspace (grep `\.exec(` call sites in `remotease-app-clis`, `remotease-app-dev`, `remotease-app-vps`, `remotease-shell`) to pass `&vps.ssh_user` explicitly — preserves current behavior exactly.
- New test file `crates/remotease-ssh/tests/resolve_identity.rs` (or extend existing pool test file if one exists — check `crates/remotease-ssh/tests/` first) covering:
  1. `os_user == vps.ssh_user` → `Identity::Direct` using the VPS's own `key_ref`.
  2. `os_user` has a row in `vps_user_credentials` → `Identity::Direct` using that row's ref, not the VPS's.
  3. `os_user` has neither → `Identity::SudoFallback { via }` where `via == vps.ssh_user`.
(These need `Identity` and `resolve_identity` to be `pub(crate)` with a `#[cfg(test)]` re-export, or tested via an integration test in the same crate using a test-only pub wrapper — check how `auth_material` is currently tested, if at all, and mirror that visibility pattern.)

Verify: `cargo test -p remotease-ssh resolve_identity` — fails to compile.

### Task 4 — GREEN: implement resolve_identity + rekey, make Task 3 pass
Write the actual `Identity` enum, `resolve_identity`, `shell_quote`, rekeyed `conns`, and updated `exec` signature in `pool.rs`; fix every call site found by the grep in Task 3.
Verify:
- `cargo test -p remotease-ssh` — all pass, including the 3 new cases.
- `cargo build --workspace --offline` — every caller of the old 2-arg `exec` now compiles with 3 args.
Success: full workspace builds; `resolve_identity` tests pass; no other `ssh.exec`-shaped capability's external JSON contract changed (internal signature only).

### Task 5 — RED: `vps.list_users` capability
File: new `crates/apps/remotease-app-vps/src/list_users.rs`, registered in that crate's `lib.rs` next to other vps capabilities (check `crates/apps/remotease-app-vps/src/lib.rs` for the registration pattern used by e.g. `vps.probe` and mirror it exactly — input schema, capability name string, submit fn).
- Capability `vps.list_users`, input `{ vps_id: integer }`, output `{ users: [{ name: string, home: string }] }`.
- Implementation: `ssh.exec(vps_id, &vps.ssh_user, "getent passwd")`, parse lines `name:x:uid:gid:gecos:home:shell`, keep rows where `uid == 0 || uid >= 1000` and `shell` not in `["/usr/sbin/nologin", "/bin/false", "/sbin/nologin"]`, sort with `vps.ssh_user` first then alphabetically by name.
- New test file `crates/apps/remotease-app-vps/tests/list_users.rs` with a unit test for the pure parsing/filter function (extract it as `pub(crate) fn parse_passwd(raw: &str, ssh_user: &str) -> Vec<PasswdUser>` so it's testable without SSH) against a fixture string containing: root, a uid-998 system user, a nologin-shell user, and two real uid≥1000 users — asserts exactly `[root, <alpha-first-real>, <alpha-second-real>]` order and that the system/nologin rows are excluded.

Verify: `cargo test -p remotease-app-vps parse_passwd` — fails (module/fn don't exist).

### Task 6 — GREEN: implement `vps.list_users`
Write `list_users.rs` per Task 5, register capability.
Verify: `cargo test -p remotease-app-vps` passes; `cargo build --workspace --offline` compiles.

### Task 7 — RED: `vps.user_credentials.add/list/remove` capabilities
File: new `crates/apps/remotease-app-vps/src/user_credentials.rs`, same registration pattern.
- `vps.user_credentials.add` — input `{ vps_id, os_user, kind: "password"|"key", value: string, passphrase?: string }`. Mirrors the exact seal flow `vps.import`'s key path uses (`secrets.put` with passphrase handling) — read `crates/apps/remotease-app-vps/src/import.rs`'s key-unlock code first and reuse the same helper/logic rather than re-deriving it; calls `inventory.put_user_credential(vps_id, os_user, ...)`.
- `vps.user_credentials.list` — input `{ vps_id }`, output `{ credentials: [{ os_user, kind }] }` (kind derived from whether `key_ref`/`password_ref` is set — never returns ref strings or material to the frontend beyond "configured: true/false, kind").
- `vps.user_credentials.remove` — input `{ vps_id, os_user }`.
- Test file `crates/apps/remotease-app-vps/tests/user_credentials.rs`: add → list shows it with correct kind → remove → list no longer shows it. Use the job-harness/test pattern already used by `crates/apps/remotease-app-vps/tests/import.rs` (open it first and mirror its test setup for capability dispatch).

Verify: `cargo test -p remotease-app-vps --test user_credentials` — fails (module doesn't exist).

### Task 8 — GREEN: implement `vps.user_credentials.*`
Write `user_credentials.rs` per Task 7.
Verify: `cargo test -p remotease-app-vps` passes.

### Task 9 — RED: `user` field on `clis.install`/`upgrade`/`remove`
Files: `crates/apps/remotease-app-clis/src/core.rs` (schema + `OpInput`), `install.rs`, `upgrade.rs`, `remove.rs`.
- `tool_op` schema (core.rs `~88-106`) gains `"user": { "type": "string" }` (optional, `additionalProperties` stays `false`).
- `OpInput` (core.rs `~608-611`) gains `pub user: Option<String>`; `op_input` parses it.
- Each job's `run()` calls `exec(vps_id, input.user.as_deref().unwrap_or(&vps.ssh_user), cmd)` instead of the old 2-arg call (the `exec` helper in `install.rs` `~244-253` needs the same 3-arg threading).
- Extend the existing integration test file(s) for install (find the exact path — likely `crates/apps/remotease-app-clis/tests/*.rs`) with 3 new cases: (a) no `user` → behavior identical to an existing passing test (byte-identical executed command), (b) `user` set to a name with a `vps_user_credentials` row → connects directly (assert via a test double/fake pool if one exists, or assert the resolved `Identity` is `Direct`), (c) `user` set to a name with no row → the exec'd command string contains a `sudo -u <name>` wrapper.
(First read the existing test harness for `clis.install` to see how SSH is faked/mocked in tests — reuse that exact mechanism rather than inventing a new one.)

Verify: new test cases fail (schema/field don't exist yet).

### Task 10 — GREEN: thread `user` through clis jobs
Implement per Task 9.
Verify: `cargo test -p remotease-app-clis` passes, including the 3 new cases plus all pre-existing ones (regression check — no existing test's expected command string changes).

### Task 11 — RED/GREEN: same `user` field for `dev.setup`/`dev.uninstall`
Mirror Tasks 9–10 exactly for `crates/apps/remotease-app-dev` (`core.rs` schema/`OpInput`, `setup.rs`, `uninstall.rs`, their test file). Same 3-case pattern.
Verify: `cargo test -p remotease-app-dev` passes.

### Task 12 — RED/GREEN: `os_user` on terminal session open
File: `crates/remotease-shell/src/lib.rs` (session-open fn — find its exact name/signature first, e.g. grep `pub async fn open` or similar) + `crates/remotease-shell/tests/shell.rs`.
- Session open gains optional `os_user: Option<&str>`. Resolution: `resolve_identity` as before; if `SudoFallback`, the shell's first command becomes `sudo -u <user> -i` instead of the user's normal login shell invocation, otherwise unchanged.
- Extend `shell.rs` tests with a case asserting the sudo-wrapped entry command appears when `os_user` has no credential row, and an identical-to-today case when `os_user` is omitted.
Verify: `cargo test -p remotease-shell` passes (new + all pre-existing cases).

### Task 13 — Backend regression sweep
Verify: `cargo test --workspace --offline` and `cargo build --workspace --offline` both pass clean. Success: zero failures, zero new warnings introduced by this plan's changes (`cargo build` output diffed against a pre-change baseline if easy; otherwise eyeball for new warnings in touched files).

### Task 14 — Frontend: `api.ts` plumbing
File: `ui/src/api.ts`.
- Add `listUsers(vpsId)`, `addUserCredential(vpsId, osUser, kind, value, passphrase?)`, `listUserCredentials(vpsId)`, `removeUserCredential(vpsId, osUser)`.
- Extend `clisInstall`/`clisUpgrade`/`clisRemove` signatures with an optional `user?: string` forwarded into the `invoke` payload only when present (so omitted stays omitted, not `null`, matching the backend's optional-field contract).
No RED/GREEN test framework for this file beyond TypeScript's own compiler — Verify: `cd ui && npx tsc --noEmit` passes.

### Task 15 — Frontend: shared `SshCredentialForm` extraction
File: new `ui/src/components/SshCredentialForm.tsx`, extracted from `ui/src/pages/Import.tsx`'s existing key/password entry form (radio Password/SSH key, file picker, passphrase field, PEM regex validation) so it's reusable with a generic `onSubmit(kind, value, passphrase?)` prop instead of being wired directly to `vps.import`.
- `Import.tsx` is refactored to use the extracted component with its existing `vps.import`-calling `onSubmit`.
- Add `ui/src/components/SshCredentialForm.test.tsx` (mirror the existing test style in `ui/src/ui/buttonTooltips.test.ts`) asserting: PEM regex gates the submit button, and `onSubmit` receives the right `(kind, value, passphrase)` tuple for both the password and key paths.
Verify: `cd ui && npm test -- SshCredentialForm` passes; manually reload Import page in dev server and confirm VPS import still works end to end (golden path: import with password, import with key+passphrase).

### Task 16 — Frontend: Users panel per VPS
File: new `ui/src/pages/VpsUsers.tsx` (or a section in the existing VM detail view — check `ui/src/pages/Fleet.tsx` for how VM detail is currently rendered and place it there if there's already a per-VM detail panel, rather than a wholly separate route).
- Lists `listUsers(vpsId)` results; per user shows resolution-mode badge from `listUserCredentials(vpsId)` (configured vs sudo-fallback vs orchestration-identity-is-this-user).
- "Add credential" opens `SshCredentialForm`, calling `addUserCredential`.
- "Remove" calls `removeUserCredential`.
Verify: start dev server (`npm run dev` in `ui/`), open a VM's Users panel, add a credential for a non-root user, confirm it appears with "direct" badge and removing it reverts to "sudo fallback" badge.

### Task 17 — Frontend: user picker on Fleet install/upgrade/remove
File: `ui/src/pages/Fleet.tsx`.
- Dropdown (from `listUsers`) next to each tool's install/upgrade/remove controls, defaulting to the VM's `ssh_user`; each option shows the direct/sudo-fallback badge from Task 16's data.
- "Install for all users" toggle: when on, disables the dropdown and fans out one `clisInstall`/etc. call per user from `listUsers`.
Verify: in the dev server, install a tool targeting a specific non-default user (confirm via a terminal/job log that it landed in that user's home, not root's), then toggle "all users" and confirm one job per discovered user appears in the job list.

### Task 18 — Frontend: user picker on Dev setup/uninstall and Terminal
Files: wherever dev setup/uninstall UI lives (grep for the component calling `devSetup`/`devUninstall` in `ui/src/api.ts` callers) and `ui/src/pages/Terminal.tsx`.
- Same dropdown pattern as Task 17 for dev setup/uninstall.
- Terminal: user picker when opening a new session, defaulting to orchestration identity.
Verify: open a terminal session as a non-default user with no configured credential, confirm the shell lands as that user (`whoami` matches) via the sudo-fallback path; repeat for a user with a configured credential and confirm it connects directly (no sudo wrapper visible in the session's first command).

### Task 19 — Full-branch verification
Verify: `cargo test --workspace --offline`, `cargo build --workspace --offline`, `cd ui && npx tsc --noEmit && npm test`. Success: everything green; manually re-walk the golden path from the spec's Definition of Done (import a VPS, add a per-user credential, install a tool for that user directly, install for a different user via sudo fallback, install for all users, open a terminal as a non-default user) before calling the plan done.

[x] Approved by user
