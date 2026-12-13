# Spec: 2026-10-28-main-codebase-review

## Scope

Review the Remotease codebase at `origin/main` commit `95bd67907b7407cc6b6c1f2865ac9e6ee680add4`. Produce an evidence-based, prioritized register of bugs and improvements, then use it to create a test-first remediation plan. This is a review and planning task only; implementation requires a separately approved plan.

The review covered all 485 tracked paths at the selected ref with a static scan for likely credentials and external URL hosts, then traced the main security and lifecycle paths across the web/API boundary, job approvals, secrets, SSH, plugins, provider integrations, runner utilities, local VMs, CLI bootstrap, CI, and the UI. Targeted tests and repository-configured dependency audits were run where available.

### Findings

1. **P1 — GitHub runner status can execute injected shell text.** Setup reads the service name from `<work_dir>/.service` and persists it without validation. The runner directory is owned by the runner user, while `util.gh_runner.status` interpolates the persisted string directly into `systemctl` and `journalctl` commands passed to `ssh.exec`. A workflow that replaces `.service` can therefore plant command text for a later status call. Evidence: `crates/apps/remotease-app-utilities/src/gh_runner_setup.rs`, `gh_runner_status.rs`, and `recipes/gh-runner-setup.yml`.

2. **P1 — The Rust formatting check fails on this ref.** `cargo fmt --all -- --check` reports formatting differences in multiple Rust files, including the recently added utilities and recipe code. CI runs the same check in `.github/workflows/ci.yml`.

3. **P1 — A route-coverage test fails on this ref.** `remotease-web/tests/route_matrix.rs::every_router_path_has_a_matrix_row` fails because `/shells/history` is registered but missing from `PROTECTED`. The test suite stops at that failure.

4. **P1 — The configured Cargo dependency audit fails.** `cargo deny --all-features check` reports advisories affecting `crypto-bigint 0.7.5`, `ctutils 0.4.2`, `tokio 1.53.1`, `zstd 0.13.3`, `zstd-safe 7.3.0`, and `zstd-sys 2.1.0`; it also rejects yanked `crypto-bigint 0.7.5`. The same check reports `remotease-recipes` as unlicensed because its manifest has no license metadata and is not marked `publish = false`. The audit workflow runs this policy.

5. **P1 — The configured UI dependency audit fails.** `npm audit --audit-level=high` reports high-severity advisories in `undici 8.11.2`, pulled transitively through `jsdom` as a development dependency; npm reports a fix is available. The audit workflow treats high advisories as blocking.

6. **P2 — Secret-store rollback is not atomic with persistence.** `put` and `delete` mutate the shared index, release its mutex, then call `persist`; only the snapshot/write section is serialized by `write_lock`. If one persistence attempt fails while another concurrent mutation successfully writes a snapshot containing the first operation’s temporary state, rollback can leave in-memory and durable indexes inconsistent. Current tests cover concurrent successful writes and isolated persistence failures, but not this interleaving. Evidence: `crates/remotease-secrets/src/store.rs` and `crates/remotease-secrets/tests/store.rs`.

7. **P2 — Plugin activation leaks capability-name allocations.** `PluginCapability::new` uses `Box::leak` for every capability name. Plugin revoke, consent, updates, and rescans can deactivate and reactivate adapters, so these allocations are not limited to one per process-lifetime capability. Evidence: `crates/remotease-plugins/src/capability.rs` and plugin lifecycle paths in `crates/remotease-core/src/plugins.rs`.

8. **P2 — Agent identity and rate-limit state can grow without bound.** `/api/agent/session` adds IDs to `AppState.agent_sessions` with no expiry or removal path, and the rate limiter retains buckets keyed by actor for the process lifetime. Repeated distinct agent registrations and capability calls can grow both maps. Evidence: `crates/remotease-web/src/routes.rs`, `crates/remotease-web/src/lib.rs`, and `crates/remotease-registry/src/ratelimit.rs`.

9. **P3 — The standalone Wasm fixture lockfile is stale.** `crates/remotease-plugins/examples/hello-guest/Cargo.lock` records local plugin ABI/SDK versions `0.1.0` while the workspace packages are `0.2.0`; the targeted integration test regenerated those entries during the review. Keep the fixture lockfile in sync and make fixture builds reject lockfile drift.

10. **P3 — README release workflow guidance is stale.** `README.md` directs maintainers to move `docs/release.yml` into `.github/workflows/release.yml`, although the latter already exists in the reviewed tree.

## Out of scope

- Implementing any source, test, dependency, CI, or documentation fixes.
- Changing security policy, advisory ignores, dependency policy, or lockfiles as part of the review.
- Running the entire CI matrix or installing UI dependencies. The local UI test command could not start because `vitest` is not installed.
- Generating Graphify artifacts. The Graphify pipeline writes local output, and this review was authorized for read-only inspection and the approved Superpowers documents only.
- Reviewing refs other than `origin/main` at `95bd67907b7407cc6b6c1f2865ac9e6ee680add4`.

## Definitions of done

- The findings list includes priority, impact, exact code/config references, confidence, and validation evidence; static hypotheses are distinguished from reproduced failures.
- The remediation plan is sequenced by risk and dependency, with each task naming exact files, a failing test or deterministic RED check, the GREEN change, a verification command, and a measurable success condition.
- The plan includes regression coverage for the runner service-name injection and secret-store persistence interleaving, plus fixes for the observed formatting, route-matrix, Cargo audit, and npm audit failures.
- Targeted validation results and limitations are recorded without claiming that the full workspace or UI suite passed.
- No production code is changed before the implementation plan is explicitly approved.

## Approval

- [x] Approved by user
