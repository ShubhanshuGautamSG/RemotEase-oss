# Spec: 2026-10-29-e2e-coverage-and-remediation

## Scope

Supersedes and extends `docs/superpowers/specs/2026-10-28-main-codebase-review-design.md`. That review (ref `95bd679`, approved) found 10 issues; its remediation plan was drafted but never approved. This spec folds those findings into one combined effort together with a new goal: solid browser e2e coverage for functionality implemented since the e2e suite (`e2e/scenarios/01`–`06`) was last extended.

The existing e2e suite covers: sign-in, all 11 views rendering, passkey approval, token rotation/backup, PWA installability, and SSH key import. It does **not** cover, end-to-end through the real binary and real UI:

- Local VM lifecycle — detect hypervisor, deploy, console, approval-gated destroy (`ui/src/pages/Vms.tsx`, `crates/apps/remotease-app-localvm`: `localvm.detect`/`deploy`/`destroy`). (Note: a separate, unmerged `vm-discovery-and-cleanup` worktree exists with its own draft spec for *inventory* discovery/cleanup — that is unimplemented future work and out of scope here; this item is about the already-merged local-VM feature.)
- One-click utility recipes: GitHub Actions runner setup/status/remove (`ui/src/pages/Marketplace.tsx`, `crates/apps/remotease-app-utilities`, `crates/remotease-recipes`).
- Per-user SSH credentials across install/upgrade/remove and the in-app terminal (`crates/apps/remotease-app-dev`, `ui/src/pages/Terminal.tsx`, `ui/src/pages/Dev.tsx`).
- Job approvals end-to-end, including the Oracle free-server job-approval card fixed in #100 (`ui/src/pages/Backlog.tsx`, `ui/src/pages/JobView.tsx`).
- Terminal session resume and choose-start-directory (`ui/src/pages/Terminal.tsx`).

### Carried-forward findings (from the 2026-10-28 review, unchanged)

1. P1 — GH runner `status` interpolates an unvalidated, attacker-controllable `.service` value into `systemctl`/`journalctl` via `ssh.exec`.
2. P1 — `cargo fmt --all -- --check` fails on `origin/main`.
3. P1 — `remotease-web/tests/route_matrix.rs::every_router_path_has_a_matrix_row` fails (`/shells/history` unregistered in `PROTECTED`).
4. P1 — `cargo deny --all-features check` fails (advisories on `crypto-bigint`, `ctutils`, `tokio`, `zstd`/`zstd-safe`/`zstd-sys`; `remotease-recipes` unlicensed).
5. P1 — `npm audit --audit-level=high` fails (`undici` via `jsdom`).
6. P2 — Secret-store `put`/`delete` rollback is not atomic with persistence under concurrent mutation.
7. P2 — `PluginCapability::new` leaks capability-name allocations via `Box::leak` on every (re)activation.
8. P2 — `/api/agent/session` agent-session set and rate-limiter buckets grow unbounded.
9. P3 — `crates/remotease-plugins/examples/hello-guest/Cargo.lock` is stale relative to workspace versions.
10. P3 — `README.md` release-workflow guidance points at a nonexistent path.

These carry the same priority, evidence, and fix approach as the original plan's Tasks 1–16; this spec does not re-derive them, only re-sequences their execution alongside new e2e work.

### New e2e scenarios

11. **`07-local-vm-lifecycle`** — Drive the Fleet "Local VMs" card: `localvm.detect` reports hypervisor availability, `localvm.deploy` submits a durable job that reaches a terminal state, the deployed VM appears in the list, and `localvm.destroy`'s approval gate is honored before teardown. Skips cleanly where no local hypervisor is present (mirrors `startSshd`'s `skip()` pattern).
12. **`08-gh-runner-utility`** — Drive the Marketplace "GitHub Actions runner" recipe end-to-end against a mock/local SSH target: setup produces a running job, status reflects it, remove tears it down. Exercises the Task-2 validator from finding #1 as a live regression guard, not just a unit test.
13. **`09-per-user-ssh-credentials`** — Prove install/upgrade/remove provisions and revokes a per-user SSH credential, and that the in-app Terminal can open a session using it.
14. **`10-job-approval-flow`** — Drive a job from Backlog through approval to completion in JobView, including the Oracle free-server approval card surfaced inline (per #100).
15. **`11-terminal-resume`** — Open a terminal session, choose a start directory, disconnect, and resume the same session, proving history/state survives.

## Out of scope

- Re-reviewing code outside what's needed to write the above scenarios and fix the carried-forward findings; no new static review pass.
- Any UI redesign or new product behavior beyond what's needed to make a scenario pass (e.g., no new cleanup UX beyond what `Vms.tsx` already exposes).
- CI pipeline changes beyond what finding #2–#5 already require.
- Running against real cloud providers (Oracle, GitHub-hosted runners); scenarios use local/mock SSH targets as `06` does.

## Definitions of done

- All 16 original remediation tasks pass their stated verify commands.
- Five new scenario files exist under `e2e/scenarios/07`–`11`, each following the existing `{ name, run({ browser, check, skip }) }` export convention, and `node e2e/run.mjs` runs all 11 scenarios green.
- Any product bug a new scenario uncovers is fixed in source, not worked around in the test.
- Final verification command from the remediation plan plus `node e2e/run.mjs` both exit 0.

## Approval

- [x] Approved by user
