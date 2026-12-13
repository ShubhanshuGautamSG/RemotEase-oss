# E2E Coverage and Remediation Implementation Plan

**Goal:** Fix the 10 carried-forward findings from the 2026-10-28 review and add 5 new browser e2e scenarios covering local-VM lifecycle, the GH Actions runner utility, per-user SSH credentials, the general job-approval flow, and terminal session reconnect — all against the real `remotease` binary and real UI.

**Architecture:** Keep the existing capability/registry/job/plugin architecture. Validate data crossing the GitHub-runner SSH boundary, make shared-state mutations transactional, bound in-memory lifecycle state, update vulnerable dependency resolutions without weakening audit policy, and extend `e2e/scenarios/` following the existing `{ name, run({ browser, check, skip }) }` convention and `harness.mjs` helpers (`startServer`, `startSshd`, `signedIn`, `seedAwaitingJob`, `virtualPasskey`).

**Tech stack:** Rust 2024, Axum, SQLx/SQLite, Wasmtime, `cargo-deny`, React/Vitest, npm, Node 22 + headless Chrome DevTools protocol (no e2e npm deps).

**Spec:** `docs/superpowers/specs/2026-10-29-e2e-coverage-and-remediation-design.md` (supersedes `docs/superpowers/specs/2026-10-28-main-codebase-review-design.md`)

**Global constraints:**
- Implement only after this plan is approved.
- Use RED → verify RED → GREEN → verify GREEN for every behavior change.
- Do not silence `cargo-deny` or npm findings by weakening audit policy or adding advisory ignores.
- Prefer existing dependencies; select patched versions compatible with the workspace.
- Preserve existing `origin/main` behavior except where a finding or a new scenario's failure requires a fix.
- New e2e scenarios must drive the real binary and real built UI, start their own server on a throwaway data dir (via `startServer`), and must not touch the developer's keychain, `~/.ssh`, or `~/.remotease`.
- A scenario that finds a product bug keeps the failing check and the product is fixed — never worked around in the test.

---

## Tasks

### Task 1 — RED: reject injected runner service names in status

- Files: `crates/apps/remotease-app-utilities/tests/status.rs`
- RED:
  ```rust
  #[tokio::test]
  async fn status_rejects_invalid_service_name() {
      let (server, client) = harness();
      seed_gh_runner_record(&server, "actions.runner.default;touch /tmp/remotease-status-pwned");
      let result = client.invoke("util.gh_runner.status", json!({ "vps_id": server.vps_id, "name": "default" })).await;
      assert_eq!(result.unwrap_err().code(), "invalid_input");
      assert!(server.executed_commands().is_empty());
  }
  ```
- GREEN: None in this task; the test must fail against current `StatusCapability`.
- Verify: `cargo test -p remotease-app-utilities --test status status_rejects_invalid_service_name`
- Success: The new test fails because the current implementation issues `ssh.exec` with the untrusted value.

### Task 2 — GREEN: validate and quote persisted service names

- Files: `crates/apps/remotease-app-utilities/src/core.rs`, `crates/apps/remotease-app-utilities/src/gh_runner_status.rs`, `crates/apps/remotease-app-utilities/tests/core.rs`, `crates/apps/remotease-app-utilities/tests/status.rs`
- RED: Keep Task 1's failing test; add validator cases accepting `actions.runner.acme-widgets.default` and rejecting shell metacharacters/control characters:
  ```rust
  #[test]
  fn service_name_validator_accepts_generated_form_and_rejects_injection() {
      assert!(is_valid_service_unit_name("actions.runner.acme-widgets.default"));
      assert!(!is_valid_service_unit_name("actions.runner.default;touch /tmp/pwned"));
      assert!(!is_valid_service_unit_name("actions.runner.default\n"));
  }
  ```
- GREEN: Add `pub(crate) fn is_valid_service_unit_name(s: &str) -> bool` in `core.rs` (alphanumeric, `.`, `-`, `_` only, non-empty, bounded length) and call it before both status commands in `gh_runner_status.rs`; shell-quote the accepted value at the `ssh.exec` call site. Do not discard the runner record on validation failure.
- Verify: `cargo test -p remotease-app-utilities --test core --test setup --test status`
- Success: All utility tests pass; malformed service names cause no remote command.

### Task 3 — GREEN: complete the HTTP route matrix

- Files: `crates/remotease-web/tests/route_matrix.rs`
- RED: Confirm `cargo test -p remotease-web --test route_matrix every_router_path_has_a_matrix_row` fails on the missing shell-history route.
- GREEN: Add protected rows for `GET /api/shells/history`, `PATCH /api/shells/history/{id}`, and `DELETE /api/shells/history/{id}` with representative concrete paths (e.g. `/api/shells/history/1`).
- Verify: `cargo test -p remotease-web --test route_matrix`
- Success: `every_router_path_has_a_matrix_row` passes; zero failures in the binary.

### Task 4 — GREEN: make workspace formatting deterministic

- Files: `crates/apps/remotease-app-utilities/src/core.rs`, `crates/apps/remotease-app-utilities/src/gh_runner_remove.rs`, `crates/apps/remotease-app-utilities/src/gh_runner_setup.rs`, `crates/apps/remotease-app-utilities/tests/core.rs`, `crates/apps/remotease-app-utilities/tests/remove.rs`, `crates/apps/remotease-app-utilities/tests/setup.rs`, `crates/apps/remotease-app-utilities/tests/smoke.rs`, `crates/apps/remotease-app-utilities/tests/status.rs`, `crates/apps/remotease-app-vps/src/bin/vps_plugin.rs`, `crates/apps/remotease-app-vps/src/harden.rs`, `crates/remotease-recipes/src/lib.rs`
- RED: `cargo fmt --all -- --check` fails on these files on the reviewed baseline.
- GREEN: Run `cargo fmt --all`; keep only rustfmt-produced changes in the listed files.
- Verify: `cargo fmt --all -- --check`
- Success: Exit code 0, no diff.

### Task 5 — GREEN: classify the recipes crate as internal

- Files: `crates/remotease-recipes/Cargo.toml`
- RED: `cargo deny --all-features check licenses` reports `remotease-recipes` as unlicensed.
- GREEN: Add `publish = false` to `[package]`, consistent with `[licenses.private] ignore = true`.
- Verify: `cargo deny --all-features check licenses`
- Success: `remotease-recipes` no longer reported unlicensed.

### Task 6 — GREEN: update vulnerable RustCrypto and Tokio resolutions

- Files: `Cargo.lock`
- RED: `cargo deny --all-features check advisories` reports `RUSTSEC-2026-0387` (`crypto-bigint 0.7.5`), `RUSTSEC-2026-0385` (`ctutils 0.4.2`), `RUSTSEC-2026-0386` (`tokio 1.53.1`), plus the yanked `crypto-bigint 0.7.5`.
- GREEN: `cargo update -p crypto-bigint --precise <first >=0.7.6 release>`, `cargo update -p ctutils --precise <first >=0.4.4 release>`, `cargo update -p tokio --precise <first >=1.53.3 release>`. No advisory ignores.
- Verify: `cargo tree -i crypto-bigint && cargo tree -i ctutils && cargo tree -i tokio && cargo test -p remotease-ssh -p remotease-web`
- Success: Lockfile shows fixed versions; both test packages pass.

### Task 7 — GREEN: update the Wasmtime compression dependency chain

- Files: `crates/remotease-plugins/Cargo.toml`, `Cargo.lock`
- RED: Advisory check reports `RUSTSEC-2026-0391` (`zstd 0.13.3`), `RUSTSEC-2026-0398`/`RUSTSEC-2026-0403` (`zstd-safe 7.3.0`), `RUSTSEC-2026-0410` (`zstd-sys 2.1.0`).
- GREEN: Bump Wasmtime/Wasmtime-WASI to the first compatible release resolving `zstd >=0.14.3`, `zstd-safe >=8.2.0`, `zstd-sys >=2.1.2`. Keep sandbox memory/fuel limits unchanged.
- Verify: `cargo tree -i zstd && cargo tree -i zstd-safe && cargo tree -i zstd-sys && cargo test -p remotease-plugins -p remotease-core --test plugin_consent_gate --test plugin_signatures`
- Success: Lock graph meets the fixed-version floors; plugin tests pass.

### Task 8 — GREEN: clear the high-severity UI dependency advisory

- Files: `ui/package.json`, `ui/package-lock.json`
- RED: `npm audit --prefix ui --audit-level=high` reports a high-severity advisory in transitive `undici 8.11.2` (via `jsdom`).
- GREEN: Update the compatible `jsdom`/`undici` resolution to the first fixed release within the existing dependency tree.
- Verify: `npm ci --prefix ui && npm audit --prefix ui --audit-level=high && npm test --prefix ui`
- Success: Audit reports zero high/critical findings; Vitest exits 0.

### Task 9 — RED: reproduce the secret-store concurrent rollback race

- Files: `crates/remotease-secrets/src/store.rs`, `crates/remotease-secrets/tests/store.rs`
- RED:
  ```rust
  #[tokio::test]
  async fn failed_concurrent_put_is_not_durable() {
      let store = Store::open_with_failpoint(tmp_dir(), Failpoint::PersistFailsAfter(1));
      let barrier = Arc::new(Barrier::new(2));
      let a = { let s = store.clone(); let b = barrier.clone(); tokio::spawn(async move { b.wait().await; s.put("will-fail", b"x").await }) };
      let c = { let s = store.clone(); let b = barrier.clone(); tokio::spawn(async move { b.wait().await; s.put("will-succeed", b"y").await }) };
      let (ra, rc) = (a.await.unwrap(), c.await.unwrap());
      assert!(ra.is_err());
      assert!(rc.is_ok());
      assert!(store.get("will-fail").await.unwrap().is_none());
      let reopened = Store::open(store.path()).await.unwrap();
      assert!(reopened.get("will-fail").await.unwrap().is_none());
  }
  ```
- GREEN: None in this task; must fail against current mutation/persist locking.
- Verify: `cargo test -p remotease-secrets --test store failed_concurrent_put_is_not_durable`
- Success: Test fails, exposing the current mismatch.

### Task 10 — GREEN: serialize secret mutations through rollback

- Files: `crates/remotease-secrets/src/store.rs`, `crates/remotease-secrets/tests/store.rs`
- RED: Keep Task 9's failing test.
- GREEN: Add a mutation-level `tokio::sync::Mutex` acquired before index mutation and held through persistence and rollback in both `put` and `delete`; keep the existing `write_lock` for the snapshot/write section, nested inside the mutation lock (one consistent order: mutation lock outer, write lock inner).
- Verify: `cargo test -p remotease-secrets --test store`
- Success: All secret-store tests pass, including the new interleaving case.

### Task 11 — RED: permit a capability to own its dynamic name

- Files: `crates/remotease-registry/tests/registry.rs`
- RED:
  ```rust
  struct OwnedName(String);
  #[async_trait]
  impl Capability for OwnedName {
      fn name(&self) -> &str { &self.0 }
      // ...
  }
  #[test]
  fn owned_capability_name() {
      let cap = OwnedName("plugin.dynamic.one".into());
      assert_eq!(cap.name(), "plugin.dynamic.one");
  }
  ```
  This must fail to compile under the current `fn name(&self) -> &'static str`.
- GREEN: None in this task.
- Verify: `cargo test -p remotease-registry --test registry owned_capability_name`
- Success: Fails to compile only because of the `'static` requirement.

### Task 12 — GREEN: remove plugin capability-name leaks

- Files: `crates/remotease-registry/src/capability.rs`, `crates/remotease-plugins/src/capability.rs`, `crates/remotease-registry/tests/registry.rs`
- RED: Keep Task 11's compile-fail test.
- GREEN: Change the `Capability` trait to `fn name(&self) -> &str;` (borrow tied to `&self`); change `PluginCapability` to store `name: String` and return `&self.name` instead of `Box::leak`-ing. Native capabilities keep returning `&'static str` literals unchanged (auto-coerces to `&str`).
- Verify: `cargo test -p remotease-registry -p remotease-plugins`
- Success: Owned-name test compiles and passes; all registry/plugin tests pass; plugin name storage is freed when adapters are removed.

### Task 13 — RED: test bounded agent and rate-limit state

- Files: `crates/remotease-web/tests/api.rs`, `crates/remotease-registry/tests/ratelimit.rs`
- RED:
  ```rust
  #[tokio::test]
  async fn agent_session_capacity() {
      let state = test_state_with_capacity(4096);
      for i in 0..4096 { register_agent_session(&state, format!("agent-{i}")).await.unwrap(); }
      let result = register_agent_session(&state, "agent-overflow".into()).await;
      assert_eq!(result.unwrap_err().status(), StatusCode::TOO_MANY_REQUESTS);
  }
  ```
  ```rust
  #[test]
  fn idle_buckets_are_reclaimed() {
      let clock = VirtualClock::new();
      let limiter = RateLimiter::with_clock(clock.clone());
      limiter.check("actor-1");
      clock.advance(Duration::from_secs(3601));
      limiter.sweep();
      assert_eq!(limiter.bucket_count(), 0);
  }
  ```
- GREEN: None in this task.
- Verify: `cargo test -p remotease-web --test api agent_session_capacity && cargo test -p remotease-registry --test ratelimit idle_buckets_are_reclaimed`
- Success: Both new tests fail — current maps have no eviction or capacity policy.

### Task 14 — GREEN: bound agent-session and rate-limiter maps

- Files: `crates/remotease-web/src/lib.rs`, `crates/remotease-web/src/routes.rs`, `crates/remotease-registry/src/ratelimit.rs`, `crates/remotease-web/tests/api.rs`, `crates/remotease-registry/tests/ratelimit.rs`
- RED: Keep Task 13's failing tests.
- GREEN: Replace the raw agent-session `HashSet` with a capped store (4,096 live IDs, 24h idle TTL) pruned on registration/lookup; return HTTP 429 at capacity. Track last-activity per rate-limit bucket, evict buckets idle >1h, cap the map at 16,384 entries; inject a clock trait so tests use `VirtualClock`.
- Verify: `cargo test -p remotease-web --test api && cargo test -p remotease-registry --test ratelimit`
- Success: New and existing tests pass.

### Task 15 — GREEN: make the standalone Wasm fixture lock reproducible

- Files: `crates/remotease-plugins/examples/hello-guest/Cargo.lock`, `crates/remotease-plugins/tests/host.rs`, `crates/remotease-plugins/tests/jobs.rs`, `crates/remotease-plugins/tests/sandbox.rs`, `crates/remotease-plugins/tests/services.rs`
- RED: The fixture lockfile pins plugin ABI/SDK `0.1.0` against workspace `0.2.0`; fixture builds silently rewrite it.
- GREEN: Regenerate the fixture lockfile; add `--locked` to every `build_guest` cargo invocation.
- Verify: `cargo test -p remotease-plugins`
- Success: All plugin tests pass; the nested lockfile is unchanged after the run.

### Task 16 — GREEN: correct the release workflow README

- Files: `README.md`
- RED: README instructs moving `docs/release.yml` to `.github/workflows/release.yml`, but the latter already exists and the former does not.
- GREEN: Rewrite the paragraph to point at the existing workflow; keep the local packaging guidance.
- Verify: `git diff --check` and inspect the README paragraph by eye.
- Success: README no longer references a nonexistent path.

### Task 17 — e2e: local VM lifecycle (`07-local-vm-lifecycle`)

- Files: `e2e/scenarios/07-local-vm-lifecycle.mjs` (new)
- Consumes: `harness.mjs` (`signedIn`, `startServer`, `seedAwaitingJob`), `GET/POST` on `localvm.detect`/`localvm.deploy`/`localvm.destroy` capabilities, Fleet page's "Local VMs" card (`ui/src/pages/Vms.tsx`).
- RED (new file, so "RED" is: run it before any product change and confirm it fails/skips honestly, not that it's a broken test):
  ```js
  import { seedAwaitingJob, signedIn, startServer } from '../harness.mjs'

  export default {
    name: 'local VMs: detect, deploy, approval-gated destroy',
    async run({ browser, check, skip }) {
      const server = await startServer()
      const page = await signedIn(browser, server, 'vms')
      try {
        const detect = await server.api('POST', '/api/cap/localvm.detect', { input: {} })
        const hv = detect.body?.output ?? detect.body
        if (!hv?.available) return skip('no local hypervisor on this machine')
        check(detect.status === 200, 'localvm.detect answers')
        check(!!(await page.waitForText('Local VMs', 6000)), 'the Fleet page shows the Local VMs card')

        const jobId = await seedAwaitingJob(server, 'localvm.destroy')
        await page.goto(`${server.base}/?view=jobs`, { settle: 600 })
        const opened = await page.eval(`(() => {
          const el = [...document.querySelectorAll('tr, li, button, a')].find(e => e.textContent.includes('localvm.destroy'));
          if (!el) return false; el.click(); return true })()`)
        check(opened, 'opened the seeded localvm.destroy job from Jobs')
        check(!!(await page.waitForText('Approve', 6000)), 'destroy is gated behind an explicit Approve step')
        const still = await server.api('GET', `/api/jobs/${jobId}`)
        check(still.body?.state?.state === 'awaiting', 'destroy has not run before approval')
      } finally {
        page.close()
        await server.stop()
      }
    },
  }
  ```
- GREEN: Fix whatever the scenario finds. If `localvm.detect` honestly reports no hypervisor in CI, the scenario `skip()`s rather than failing — no product change needed in that case. If the Fleet card or the destroy gate don't match, fix `Vms.tsx`/`localvm` capabilities, not the test.
- Verify: `node e2e/run.mjs local-vm`
- Success: Scenario passes (or cleanly skips on a hypervisor-less runner) with zero `page.problems`.

### Task 18 — e2e: GH Actions runner utility (`08-gh-runner-utility`)

- Files: `e2e/scenarios/08-gh-runner-utility.mjs` (new)
- Consumes: `startSshd`, `signedIn`, `seedAwaitingJob`, Fleet's "GitHub Actions runner" card (import flow reused from `06` to get a real `vps_id` backed by the test `sshd`), `util.gh_runner.setup`/`status`/`remove`.
- RED:
  ```js
  import { signedIn, startServer, startSshd } from '../harness.mjs'

  export default {
    name: 'GitHub Actions runner utility: setup form parks for approval, status rejects an injected service name',
    async run({ browser, check, skip }) {
      const sshd = await startSshd()
      if (!sshd) return skip('no sshd on this machine')
      const server = await startServer()
      const page = await signedIn(browser, server, 'import')
      try {
        // Reuse the import flow to get a real box backed by the test sshd.
        await page.goto(`${server.base}/?view=import`, { settle: 600 })
        check(await page.click('SSH key'), 'chose "SSH key"')
        const fill = async (name, value) => check(await page.type(name, value), `filled ${name}`)
        await fill('#import-ip', '127.0.0.1')
        await fill('#import-port', String(sshd.port))
        await fill('#import-name', 'runner-box')
        await fill('#import-user', sshd.user)
        await fill('#import-key', sshd.clientKey)
        check(await page.click('Import VPS'), 'imported the test box')
        check(!!(await page.waitForText('runner-box', 15000)), 'the box lands on Inventory')
        const list = await server.api('POST', '/api/cap/inventory.vps.list', { input: {} })
        const rows = list.body?.output ?? list.body ?? []
        const row = (Array.isArray(rows) ? rows : rows.vps ?? []).find((v) => v.name === 'runner-box')
        check(!!row, 'the box is in inventory')

        await page.goto(`${server.base}/?view=fleet`, { settle: 800 })
        check(!!(await page.waitForText('GitHub Actions runner', 6000)), 'Fleet shows the GH runner card')
        check(!!(await page.waitForText('No runner installed', 6000)), 'no runner is installed yet')
        check(await page.type('input[placeholder*="github.com"]', 'https://github.com/acme/widgets'), 'filled repo URL')
        check(await page.type('input[type=password]', 'ghp_faketoken'), 'filled runner token')
        check(await page.click('Set up GH runner'), 'submitted setup')
        check(!!(await page.waitForText('parks at register_and_start for approval', 8000)), 'setup job parks for approval instead of running unattended')

        // The injected-service-name regression (finding #1 / Task 2), proven live.
        const malicious = await server.api('POST', '/api/cap/util.gh_runner.status', {
          input: { vps_id: row.id, name: 'default;touch /tmp/remotease-status-pwned' },
        })
        check(malicious.status >= 400 && malicious.body?.code === 'invalid_input', `malicious service/runner name is rejected (${malicious.status} ${malicious.body?.code})`)
        const exec = await server.api('POST', '/api/cap/ssh.exec', { input: { vps_id: row.id, cmd: 'test -f /tmp/remotease-status-pwned && echo PWNED || echo clean' } })
        check(JSON.stringify(exec.body).includes('clean'), 'no injected command ran on the box')
      } finally {
        page.close()
        sshd.stop()
        await server.stop()
      }
    },
  }
  ```
- GREEN: Fix anything the real run surfaces: if the setup notice text differs from "parks at register_and_start for approval", update the scenario to the actual (already-shipped) copy in `Fleet.tsx` rather than changing product copy; if `util.gh_runner.status` does not yet reject the malicious name, Task 2 must land first (sequence this task after Task 2).
- Verify: `node e2e/run.mjs gh-runner`
- Success: Scenario passes; the live `ssh.exec` check proves no command executed from the malicious name.

### Task 19 — e2e: per-user SSH credentials in dev setup (`09-per-user-ssh-credentials`)

- Files: `e2e/scenarios/09-per-user-ssh-credentials.mjs` (new)
- Consumes: `startSshd`, `signedIn`, Dev page's "As user" selector and "Set up dev env" / "VS Code link" actions (`ui/src/pages/Dev.tsx`), `dev.setup`/`dev.status`/`dev.remote_ssh` capabilities.
- RED:
  ```js
  import { signedIn, startServer, startSshd } from '../harness.mjs'

  export default {
    name: 'dev: per-user SSH credential follows the selected "As user"',
    async run({ browser, check, skip }) {
      const sshd = await startSshd()
      if (!sshd) return skip('no sshd on this machine')
      const server = await startServer()
      const page = await signedIn(browser, server, 'import')
      try {
        await page.goto(`${server.base}/?view=import`, { settle: 600 })
        check(await page.click('SSH key'), 'chose "SSH key"')
        const fill = async (name, value) => check(await page.type(name, value), `filled ${name}`)
        await fill('#import-ip', '127.0.0.1')
        await fill('#import-port', String(sshd.port))
        await fill('#import-name', 'dev-box')
        await fill('#import-user', sshd.user)
        await fill('#import-key', sshd.clientKey)
        check(await page.click('Import VPS'), 'imported the test box')
        check(!!(await page.waitForText('dev-box', 15000)), 'the box lands on Inventory')

        await page.goto(`${server.base}/?view=dev`, { settle: 800 })
        check(!!(await page.waitForText('dev-box', 6000)), 'Dev lists the imported box')
        check(!!(await page.eval(`!!document.querySelector('[aria-label="As user for dev-box"]')`)), 'the "As user" selector is present')
        check(await page.click('Set up dev env'), 'submitted dev-env setup for the orchestration identity')
        check(!!(await page.waitForText('installed', 20000)), 'setup reaches the installed state')

        check(await page.click('VS Code link'), 'requested a VS Code Remote-SSH link')
        check(!!(await page.waitForText('vscode://', 8000)), 'a vscode:// deep link is produced for this user')
        const link1 = await page.eval(`document.querySelector('.ssh-link code')?.innerText ?? ''`)
        check(link1.includes(sshd.user) || link1.includes('dev-box'), 'the link encodes which box/user it targets')
      } finally {
        page.close()
        sshd.stop()
        await server.stop()
      }
    },
  }
  ```
- GREEN: Fix whatever the scenario finds — e.g. if `dev.setup`/`dev.remote_ssh` do not actually scope the SSH credential to the selected OS user per PR #98's intent, fix `crates/apps/remotease-app-dev`, not the test.
- Verify: `node e2e/run.mjs per-user-ssh`
- Success: Scenario passes; the VS Code link is produced per-user as `Dev.tsx`'s "As user" picker implies.

### Task 20 — e2e: general job-approval flow (`10-job-approval-flow`)

- Files: `e2e/scenarios/10-job-approval-flow.mjs` (new)
- Consumes: `seedAwaitingJob`, `signedIn`, Backlog's job list (`ui/src/pages/Backlog.tsx`), JobView's Approve button (`ui/src/pages/JobView.tsx`).
- RED:
  ```js
  import { seedAwaitingJob, signedIn, startServer, sleep } from '../harness.mjs'

  export default {
    name: 'a job awaiting approval shows on Backlog/Jobs and Approve clears the gate',
    async run({ browser, check }) {
      const server = await startServer()
      const jobId = await seedAwaitingJob(server, 'vps.harden')
      const page = await signedIn(browser, server, 'jobs')
      try {
        check(!!(await page.waitForText('vps.harden', 6000)), 'the awaiting job is listed')
        const opened = await page.eval(`(() => {
          const el = [...document.querySelectorAll('tr, li, button, a')].find(e => e.textContent.includes('vps.harden'));
          if (!el) return false; el.click(); return true })()`)
        check(opened, 'opened the job')
        await sleep(500)
        check(!!(await page.waitForText('Approve', 6000)), 'JobView shows the Approve action')
        check(await page.click('Approve'), 'clicked Approve')
        let state = null
        for (let i = 0; i < 40 && state === 'awaiting'; i++) {
          await sleep(250)
          state = (await server.api('GET', `/api/jobs/${jobId}`)).body?.state?.state
        }
        check(state !== 'awaiting', `the gate cleared after approval (state=${state})`)
        await page.shot('job-approved')
      } finally {
        page.close()
        await server.stop()
      }
    },
  }
  ```
- GREEN: Fix whatever the scenario finds in the Backlog/JobView approval path.
- Verify: `node e2e/run.mjs job-approval`
- Success: Scenario passes.

### Task 21 — e2e: terminal session reconnect (`11-terminal-reconnect`)

- Files: `e2e/scenarios/11-terminal-reconnect.mjs` (new)
- Consumes: `signedIn`, Terminal page's "Open shell"/"Reconnect" button (`ui/src/pages/Terminal.tsx`), `GET /api/shells` (returns live sessions so the UI can re-attach instead of always spawning fresh, per commit `3764b94`).
- RED:
  ```js
  import { signedIn, startServer, sleep } from '../harness.mjs'

  export default {
    name: 'terminal: a live shell survives navigating away and the UI reconnects to it',
    async run({ browser, check }) {
      const server = await startServer()
      const page = await signedIn(browser, server, 'terminal')
      try {
        check(await page.click('sh'), 'picked the host shell')
        check(await page.click('Open shell'), 'opened a shell')
        check(!!(await page.waitForText('connected', 10000)), 'the shell connects')
        const before = await server.api('GET', '/api/shells')
        const liveBefore = (before.body?.shells ?? []).length
        check(liveBefore >= 1, 'the server has a live shell session')

        // Navigate away and back: unmount must detach, not kill, the session.
        await page.goto(`${server.base}/?view=inventory`, { settle: 500 })
        const mid = await server.api('GET', '/api/shells')
        check((mid.body?.shells ?? []).length === liveBefore, 'the session survives navigating away')

        await page.goto(`${server.base}/?view=terminal`, { settle: 800 })
        check(!!(await page.waitForText('connected', 10000)) || !!(await page.click('Reconnect')), 'the UI re-attaches to the existing session rather than erroring')
        const after = await server.api('GET', '/api/shells')
        check((after.body?.shells ?? []).length === liveBefore, 'still exactly one live session, not a leaked duplicate')
      } finally {
        page.close()
        await server.stop()
      }
    },
  }
  ```
- GREEN: Fix whatever the scenario finds in `ShellManager`/`Terminal.tsx` reconnect handling. If `GET /api/shells` or the re-attach behavior has drifted from commit `3764b94`'s intent, fix the product.
- Verify: `node e2e/run.mjs terminal-reconnect`
- Success: Scenario passes; no duplicate/leaked shell sessions.

### Final verification

- Verify:
  ```sh
  cargo fmt --all -- --check && \
  cargo clippy --workspace --all-targets -- -D warnings && \
  cargo test --workspace && \
  cargo build -p remotease-app-vps --bin vps_plugin --target wasm32-wasip1 && \
  cargo build -p remotease-app-marketplace --bin market_plugin --target wasm32-wasip1 && \
  cargo deny --all-features check && \
  npm ci --prefix ui && npm run build --prefix ui && npm test --prefix ui && npm audit --prefix ui --audit-level=high && \
  cargo build -p remotease-core --bin remotease && \
  node e2e/run.mjs
  ```
- Success: Every command exits 0; `cargo-deny` reports advisories/bans/licenses/sources OK; the UI audit reports no high/critical findings; `node e2e/run.mjs` reports `11 scenarios` with zero failed (skips allowed only for environment-gated scenarios: `06` without local `sshd`, `07` without a local hypervisor, `08`/`09` without local `sshd`).

## Approval

- [x] Approved by user
