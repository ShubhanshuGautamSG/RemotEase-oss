# M9: Release trust — version stamping, plugin signatures, update pipeline

## Context

M1–M8 delivered the platform through M8's consent/trust + API hardening +
docs. What remains before this is shippable as a distribution product: a
user cannot tell what version they're running, plugin trust stops at
"consent" with no author identity (any `.wasm` claims any name), and the
release pipeline produces unsigned artifacts with no update path.

M9 closes those three gaps. Non-goals: OS code signing/notarization
(requires Apple/MS certs the maintainer must provision — documented),
enabling the Tauri desktop auto-updater (scaffold stays `active: false`
until those same keys exist), a plugin marketplace/registry server.

## Constraints (standing — apply to every task)

- Never touch `.github/workflows/` — Devin's push credential lacks the
  `workflow` scope; `docs/ci.yml` + `docs/release.yml` are moved by the
  maintainer.
- No secrets, tokens, or key material in logs, audit rows, telemetry, UI,
  or error messages.
- Downloads always pinned + integrity-verified (sha256 over a signature-
  verified checksum manifest).
- Fail closed: an unverifiable signature or checksum aborts — never
  warn-and-continue on the trust path.
- Signatures NEVER bypass consent: a verified signature attests author
  identity only; `required_caps` still needs a human grant.
- `cargo fmt` + `cargo clippy --workspace --all-targets -D warnings`
  clean; `cargo test` green for every touched crate; `npx vitest run`
  green for UI changes. TDD: tests land with or before each feature.

## Tasks

### T1 — Version stamping + `/api/version`

`remotease` currently cannot report what build it is. Embed version
identity at compile time.

- `crates/remotease-core/build.rs` (new): capture `CARGO_PKG_VERSION`,
  `git rev-parse --short HEAD` (fallback "unknown" when not in a
  checkout — release builds package from a clean tag), and build date
  into `REMOTEASE_*` env consts. Crate `build = "build.rs"`.
- `remotease version` subcommand (and `--version` extended output):
  `remotease 0.1.0 (abc1234, built 2026-10-05)`.
- `GET /api/version` → `{version, git_sha, build_date}` — public like
  `/api/health` (it exposes what the UI already shows; no secrets).
- UI: version + short sha in the Settings page footer (and token-gate
  footer optional — skip).
- Tests: build script env vars present and non-empty; `/api/version`
  returns 200 unauthenticated with all three fields.

### T2 — Plugin signatures + verified publishers

Plugin trust today = content-addressed consent only. Add author
identity: ed25519 signatures over wasm bytes, verified against a
user-managed publisher trust store.

- `crates/remotease-inventory`: `publishers` table
  `(name TEXT PRIMARY KEY, pubkey TEXT NOT NULL, added_by TEXT,
  added_at INTEGER)` + `PublisherStore` CRUD (add, remove, list, get).
- `crates/remotease-core/src/plugins.rs`: `PluginSignature` = sidecar
  file `<name>.wasm.sig` next to the `.wasm`, containing
  `<publisher>:<base64-ed25519-sig>` over the exact wasm bytes (sig of
  `b"remotease-plugin-v1\0" || wasm_bytes` to domain-separate).
  Verification happens in `load_all`/`scan_dir` alongside manifest eval:
  signature present + publisher trusted + sig valid →
  `verified_publisher = Some(name)`; present but unverifiable → plugin
  is marked `signature_invalid` (new info flag) and treated like a
  tombstone: never activated, must be re-installed or the sig removed;
  absent → `verified_publisher = None`, normal consent rules apply.
  Use `ed25519-dalek` (new dep — flag: added to Cargo.toml).
- `PluginInfo`/`PluginAdminEntry` + `plugin.list` + TS type gain
  `verified_publisher: string | null` and `signature_invalid: boolean`.
- CLI: `remotease plugins sign <path.wasm> --publisher <name> --key
  <keyfile>` writes the `.sig`; `remotease plugins keygen` emits a new
  publisher keypair; `remotease plugins trust add|remove|list` manages
  the publisher store.
- UI Plugins page: badge `verified: <publisher>` (accent tone),
  `unsigned` (muted), `signature invalid` (danger, no Approve button —
  it can't activate anyway).
- Docs: `docs/plugins.md` trust-model section gains the signature
  scheme, threat boundary (sig ≠ permission), and key management.
- Tests: sign+verify round-trip; tampered bytes → invalid; untrusted
  publisher → treated as unsigned-with-invalid-sig? (decide: sig
  present but publisher unknown → still `signature_invalid`, since a
  file claiming a signature the user never trusted is suspicious);
  revoked + signed still denied; UI renders all three badges.

### T3 — Signed release manifest + `update.check`

The release pipeline produces binaries but no integrity story. Add a
signed checksum manifest and a check capability.

- `scripts/release-manifest.sh` (new): given `dist/`, emits
  `SHA256SUMS` (name + sha256 per artifact) and `SHA256SUMS.sig`
  (ed25519 over the file, same scheme/key as plugins or a dedicated
  release key — dedicated `release` keypair, distinct trust root).
- `docs/release.yml`: after packaging, run `scripts/release-manifest.sh`
  with the release private key from a GH secret
  (`REMOTEASE_RELEASE_KEY`), then emit `update.json`
  `{version, tag, sha256sums: {artifact: sha}, signature}` so a future
  updater has one machine-readable file. Public key is committed to the
  repo (`docs/release-pubkey.txt` + embedded `const RELEASE_PUBKEY`).
- `crates/remotease-platform-caps`: `update.check{}` capability —
  fetches `update.json` from the repo's latest GitHub release
  (reqwest), verifies the ed25519 signature over sha256sums before
  trusting ANY field, then reports `{current_version, latest_version,
  update_available, artifact_for_os: {name, sha256} | null}`. Network
  errors → typed error; bad signature → `InvalidInput`-style error
  refusing to report the release. `human_only` not set (agents may
  check), `long_running` not needed (single fetch, ~30s timeout).
- UI Settings page: "Check for updates" → shows result; banner-ish
  notice when newer version exists (no auto-download).
- Tests: sig-verify over fixture manifest; bad signature → error;
  version compare (`0.1.0` vs `0.2.0`); offline → typed error. No live
  network in tests — inject the fetch.

### T4 — `remotease update` self-update (unix)

Check without act leaves the tool still needing manual reinstall. Add a
guarded self-update for unix binaries (Windows can't replace a running
exe — prints instructions instead).

- `remotease update` subcommand: calls the same manifest fetch+verify as
  `update.check`, exits early when current == latest; on update: picks
  the artifact matching `env::consts::{OS,ARCH}`, downloads to a temp
  file next to the running exe, verifies sha256 against the verified
  manifest (mismatch → abort, delete temp), verifies it's an executable
  archive member, extracts `remotease` into `<exe>.new`, atomically
  renames current → `<exe>.bak` then `.new` → exe, and reports
  "updated to X — restart remotease".
- `--dry-run` flag: fetch + verify + report, no replace.
- Windows: prints "download the .zip from <release url> and replace
  remotease.exe" — no self-replace attempt.
- Tests (unix): temp-dir fake exe + injected manifest/artifact paths —
  sha mismatch aborts without touching the exe; good sha replaces and
  keeps `.bak`; current==latest is a no-op. No network — everything
  injected.

### T5 — Changelog + release gate

- `CHANGELOG.md` at repo root: keep-a-changelog format, sections for
  M1–M9 milestones (curated summaries, not commit dumps) —
  backfilled now, maintained going forward.
- `docs/release.yml`: a `verify-tag` step on tag pushes failing the
  release when the tag's `vX.Y.Z` ≠ `Cargo.toml` version.
- `docs/releasing.md` (new): maintainer runbook — bump workspace
  version, update CHANGELOG, tag, the signing secret it needs
  (`REMOTEASE_RELEASE_KEY` in GH secrets, pubkey committed), what each
  artifact is, and the deferred items (OS signing/notarization, desktop
  updater enablement, both gated on provisioned keys).

### T6 — Docs sweep

Update `docs/plugins.md` (signature scheme — overlaps T2's doc task;
merge cleanly), `docs/agent-shell.md` if agent-facing behavior changed
(it didn't — confirm only), README feature list + install section
mentioning signed artifacts + `remotease update`.

## Verification

Per-crate `cargo fmt`/`clippy -D warnings`/`cargo test`; `npx vitest
run`; `scripts/release-manifest.sh` exercised locally against a fake
`dist/`; `remotease update --dry-run` against a local file:// fixture.
Final whole-branch review in the workflow's final_review step.
