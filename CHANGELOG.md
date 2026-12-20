# Changelog

All notable changes to Remotease are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project
adheres to [Semantic Versioning](https://semver.org/).

Maintainers: on every release, move anything under `Unreleased` into a
new `## [X.Y.Z] - YYYY-MM-DD` section before tagging `vX.Y.Z` — the
`verify-tag` release gate fails the build when the tag does not match
`[workspace.package].version` in `Cargo.toml` (see `docs/releasing.md`).

## [Unreleased]

### Fixed: a stuck request could keep `remotease serve` alive after it was told to stop

- On shutdown the server now waits at most 10 seconds for in-flight requests
  (an open Ask AI stream, a WebSocket). Before, one open stream kept it
  running, and the data folder locked, forever — so after a desktop crash a
  relaunch could still fail with "secrets store is already open".

### Fixed: desktop downloads went to a random folder without saying so

- The backup archive and the backlog export (Markdown/JSON) were saved
  silently into whatever folder the desktop app happened to be launched
  from. They now go to your Downloads folder (never overwriting an earlier
  file with the same name), and a notice in the window shows the full path.

### Fixed: desktop app start-up failures were a dead-end, and a crash left a server behind

- When the desktop app could not start its server (for example "secrets
  store is already open" because another Remotease was using the same data
  folder), it showed a bare block of text with no way forward. It now shows
  a plain-words explanation with **Retry** and **Quit** buttons and the raw
  error under **Details**.
- On Linux the background server now exits when the desktop app dies, even
  on a crash or `kill -9`. Before, it stayed running, kept the data folder
  locked, and made the next launch fail.

### Fixed: links that open a new window did nothing in the desktop app

- Tested on a real Linux build: **Open IDE**, the Oracle signup/API-key
  links and every other `target="_blank"` link or `window.open` were
  silently dropped by the desktop window. They now open in your system
  browser, and a link that would navigate the app window away from
  Remotease opens in the browser instead.

### Added: one-click GitHub setup on a managed box

- **Fleet → GitHub access** installs `gh` if needed, signs the box's SSH user
  in with an access token, runs `gh auth setup-git`, and can set the commit
  name and email. The job waits for approval before signing in. See
  [docs/github-setup.md](docs/github-setup.md).
- `ssh.exec` accepts an optional `stdin`, used so the token never appears on
  a command line.
- The recipe progress dialog has a **Close** button; before, only Escape
  closed it.

### Removed: Aider support

- Aider is no longer a supported agent CLI. It is gone from the Fleet
  catalog (`clis.*`), `remotease shell --cli`, the Terminal and Fleet pages,
  `cli.status`, and the docs. Existing `clis` rows that still list `aider`
  are not valid; re-probe the box to refresh them.

### Fixed: ordering a free Oracle server left the pending approval easy to miss

- Clicking "Create free server" submitted the provision job and only
  surfaced a "view job #N" link in a banner at the very top of the
  Marketplace page — invisible once you'd scrolled down to the Oracle
  card to click the button. The card now shows its own approval callout
  right next to the button you just clicked, with a button straight to
  the job page to approve it.

### Fixed: "database is locked" when several agents or requests hit the inventory at once

- Filing a backlog suggestion, exporting the backlog and saving an activity note
  each read and then write inside a transaction that began deferred. SQLite
  refuses that read-to-write upgrade immediately (the busy timeout does not
  apply) if another connection committed in between, so two agents filing the
  same missing capability, or an export racing a suggestion, failed with
  `database is locked` (2 of 2 runs of the new tests). These transactions now
  start `BEGIN IMMEDIATE` and wait for the write lock. Concurrency tests cover
  suggest/suggest, suggest/export, notes and kv writes.

## [0.2.0] - 2026-10-20

### Import a VM with a passphrase-protected SSH key

- `hosts import --key-file` (prompts, or `--key-passphrase` /
  `REMOTEASE_IMPORT_KEY_PASSPHRASE`) and the Import page's new "Key passphrase"
  field unlock an encrypted key once. Only the unlocked key is sealed in the
  encrypted secrets store; the passphrase itself is never stored.

### Fixed: three ways a capability call could dodge or flood the audit trail

- A capability that panicked unwound through the web handler or MCP session and
  wrote **no audit row**, breaking "exactly one row per call". It now returns an
  `internal` error and is audited as `error:internal`.
- An agent could call a tool with a name of any length and the audit table
  stored all of it (1 MB in a test). Names are cut at 256 characters.
- The rate limiter only keyed real capabilities, so a runaway agent inventing
  tool names wrote an audit row per call with no bound. Unknown names now share
  one bucket per actor.

### Fixed: local VMs could signal the wrong process

- Stopping or destroying a local VM sent SIGTERM/SIGKILL to whatever pid was in
  its `qemu.pid`. After a host reboot or crash that pid may belong to an
  unrelated process, and a corrupt pidfile holding `0`, or a number above
  `i32::MAX` (which wraps to a negative pid), made `kill(2)` target a whole
  process group, or `-1`: everything the user can signal. Now the pid must be
  a real pid (2..=i32::MAX) and its command line must name that VM's directory
  before it is probed or signalled; otherwise the VM is reported `stopped`.
- New tests for the image cache and download path: digest mismatch, corrupt or
  empty cache entries, 404s and cut-off downloads leave no partial image, and
  VNC display allocation.

### Fixed: concurrent secret writes could lose a secret or corrupt the store

### Fixed: the secrets store could lose a secret, or boot under an empty key

- `SecretStore::put`/`delete` snapshotted the index and then wrote the shared
  `secrets.age.tmp` with no serialization. Two requests saving secrets at once
  (two imports, a rotation during a deploy) could interleave on that file or
  let an older snapshot land after a newer one. In a stress test with six
  threads, acknowledged `put`s were missing after reopen and some `put`s failed
  outright. Persisting is now serialized, so the last write always carries the
  newest state. Concurrent put/put and put/delete tests cover it.
- A blank `secrets.key` (a crash between creating and writing it, or a stray
  `touch`) was accepted as the passphrase `""`, silently encrypting the store
  under an empty key on every boot. It now fails closed with a message naming
  the file. The key is also written atomically (temp file, then a hard link
  that never replaces an existing key), and when two processes start on a fresh
  data dir at once, the loser adopts the winner's complete key instead of
  failing with `NoPersistentBackend`.
- New plugin-host tests feed it hostile modules (empty or truncated files, a
  `start` function that spins forever, a non-JSON manifest, duplicate
  capabilities, replies pointing outside guest memory). All come back as
  errors, with no hang or panic and no effect on other plugins.

### Fixed: CLI output

- `remotease secrets list --json` printed `{"secrets": "•••"}`: the redactor blanked
  the whole list because its key contains "secret". It now looks inside containers
  and blanks only scalar material (also `private_key`, `passphrase`, `api_key`).
- `remotease version --json` (and `-o yaml`) now emit structured output instead of
  the human line.
- A new test parses every `remotease …` command shown in the docs and README against the
  real CLI. It found two wrong examples in `docs/cli.md` (`secrets put --kind`,
  `secrets new-key --label`), now fixed.
- New `cli_standalone` tests run the real binary with no server: formats stay pure
  on stdout, no output leaks a secret or the session token, backup/restore through
  the CLI (including junk archives), exit codes, completions, and a closed pipe.

### Fixed: an approval could land on the wrong step

- Approving a job only checked that it was awaiting approval, not *which* step. A
  late or double approval (a second tab, a retried request, a slow phone) could
  therefore approve the **next** gate instead of the one the person reviewed.
  Approvals are now bound to the step: the UI and `remotease jobs approve` send the
  step they showed, and the server releases the job only while it is still parked
  there (compare-and-set). If it has moved on, the API returns `409 gate_moved`
  asking for a review of the new step. Two simultaneous approvals release the job
  once. Clients that send no step keep the old behaviour. Race tests in
  `remotease-jobs`, a route test in `remotease-web`.

### Security: dependency advisories, and a gate so they stay fixed

- `cargo deny` (policy in `deny.toml`) found 20+ open advisories. Fixed by updating:
  **wasmtime/wasmtime-wasi 49.0.2 → 49.0.3** (the plugin host: a WASI filesystem
  sandbox escape and a dozen host panics), **rustls 0.23.45 → .46** (four TLS
  issues, including a downgrade), and **zip 2 → 9** (SUID/SGID and symlink
  extraction). Our own Windows-node zip extraction also kept SUID/SGID bits from
  the archive; it now keeps permission bits only.
- Remaining advisories are unmaintained-crate notices or have no fix upstream
  (`rsa` Marvin timing attack via russh); each is listed in `deny.toml` with the
  reason and when to drop it.
- New `audit` workflow: `cargo deny check` plus `npm audit` when dependencies
  change and every Monday, since advisories appear against unchanged code.
  Workspace crates are `publish = false`.

### Fixed: SSH on slow and dead boxes

- One unreachable box no longer freezes `ssh.exec` for every other box: the
  pool locked all connections while connecting (up to 15 s); each box now has
  its own slot.
- A command that prints nothing for over a minute (a quiet `apt-get`) was
  killed by the 60 s inactivity timer; connections now send keepalives, and a
  peer that stops answering them is still dropped within about a minute.
- The auth step is time-boxed like the connect step.

### Fixed: restore and API robustness

- `remotease restore` now checks the whole archive before touching anything:
  it must be an intact gzip tarball, list each file once, and carry a SQLite
  database that passes `integrity_check`, has the Remotease tables and is not
  from a newer release. Files are staged and swapped in, and a failure part-way
  puts the old install back. Before, a junk or clipped archive was written over
  the live database, and an oversized entry was silently truncated. A backup
  that fails mid-write no longer leaves a partial archive behind.
- Unknown `/api/...` paths answer a JSON `404` instead of `200` with the UI's
  HTML. New `route_matrix` tests cover every route's auth, method and
  hostile-input behaviour.

### Fixed: found by the new browser E2E suite

- First visit no longer reloads the page under the visitor: the service worker's
  first `clients.claim()` fired the update-reload, wiping a half-pasted sign-in
  token (and a wrong token seemed to "do nothing"). Only a real update reloads now.
- With the server stopped, pages said "could not load inventory" (or the browser's
  "Failed to fetch"). A network failure now reads "Can't reach Remotease. If you
  stopped it, start it again with `remotease serve`."
- A key that can't sign in no longer bounces you to the Inventory: the Import form
  stays open with the reason and the key still in the box.
- New `e2e/` suite (CI job `e2e`): the real binary and UI in headless Chrome —
  sign-in, all views on desktop and phone, passkey approval, token rotation and
  backup download, PWA/offline, and an SSH-key import against a private `sshd`.

### Fixed: first-run sign-in

- The documented quick start (`remotease --print-token`) no longer started the
  server (a bare `remotease` shows the overview), and `serve --print-token` was
  an error, so a new user could not find the sign-in token. Now:
  `remotease token show` prints it any time, `--print-token` works on either
  side of `serve`, bare `remotease --print-token` prints the token, the serve
  banner says how to get it, and the docs use the working commands. The overview
  points at `http://localhost:…` (passkeys need it), and a missing desktop
  keychain on a headless box no longer prints a startup warning.

### Changed: Harden works for sudo users

- `vps.harden` used to need a root login. Boxes imported with a non-root user
  (a cloud image's `ubuntu`/`opc`) are now hardened by running each recipe
  step through `sudo -n sh -c`, after proving passwordless sudo works (nothing
  is changed otherwise). A box that is already hardened (signs in as `deploy`)
  has Harden greyed out. Covered by a scripted-box test and a real-shell
  quoting test; not yet run against a real cloud server.

### Added: import a server with an SSH key

- Import used to need the root password. Boxes that only allow key login (most
  cloud images, e.g. a server you created on Oracle or AWS) can now be imported
  with their SSH user and an unencrypted private key: Import page → *SSH key*,
  or `remotease hosts import --user ubuntu --key-file key.pem`. The key is
  sealed like any secret and only its ref is stored; the box is probed and its
  host key pinned. Verified against a real sshd (CLI and browser).

### Added: Oracle Cloud Always Free in the Marketplace

- New `oracle` provider: a guided card on the Marketplace page takes you from
  account sign-up to a free server (2 vCPU / 12 GB ARM, 1 vCPU / 6 GB ARM, or
  AMD Micro) in three steps. Requests are signed with your OCI API key (RSA
  SHA-256), the network is created for you, every availability domain is tried
  when ARM capacity is short, and the box is reachable over SSH like any other
  provider box. CLI: `remotease providers add oracle` (reuses `~/.oci/config`).
  See docs/marketplace.md. Tested against a local stub, not a live tenancy.

### Security: filesystem sandbox for agent CLIs (Linux)

- Operator shells start agent CLIs through `remotease sandbox-exec`, which
  applies a Landlock policy (no root, no user namespaces) and then execs the
  CLI. The CLI and everything it spawns cannot read the data dir,
  `~/.remotease`, `~/.ssh`, `~/.gnupg`, keyring files or `~/.password-store`;
  its own login and workspace keep working. The Terminal shows a
  Sandboxed / Not sandboxed badge, and the launch response has `sandboxed`.
- Fixed a stale doc comment: only `remotease-ssh` and
  `remotease-platform-caps` can decrypt secrets.

### Security: agent-scoped MCP tokens for operator shells

- Operator shells for Claude Code, Devin, Codex and Gemini connect over
  HTTP to `/mcp/{token}` with a token minted for that shell and revoked
  when it closes (the endpoint then answers 404). They no longer spawn the
  stdio bridge, which ran with the operator's session token, and the token
  never appears in the workspace or the CLI's arguments. Calls are audited
  as `agent:<shell id>`. Aider keeps the stdio bridge.

### Security: passkey-protected approvals

- Destructive-job approval can require a passkey (WebAuthn: Touch ID,
  Windows Hello, a security key). Once one is enrolled, `POST
  /api/jobs/{id}/approve` needs a fresh assertion over a single-use
  challenge bound to that job, and the bearer token alone is refused
  (`403 passkey_required`). Before this, anything that could read
  `config.json` (including agent CLIs with their own shell) could approve
  its own destructive jobs.
- Adding or removing a passkey needs an existing passkey. The first one is
  trust-on-first-use.
- `remotease jobs approve` points to the browser; `--local` (and `-y`)
  refuse to approve once a passkey exists.
- The app is now opened on `http://localhost:PORT` (WebAuthn rejects IP
  origins): serve prints it, and the desktop app loads it.
- Pure-Rust verification (ES256 and EdDSA, `ciborium` for CBOR). The new
  `passkeys` table stores public keys only. See `docs/approvals.md`.

### Architecture diagrams

- `docs/architecture/`: system context, containers, the serve internals,
  the secrets and operator data flows, and the remote-shell and approval
  sequences, written in D2 and checked against the code. A crate
  dependency graph and the database schema are generated from the code.
  Each diagram is rendered as one SVG with light and dark themes, plus an
  interactive viewer (`rendered/index.html`).
- CI (`diagrams.yml`) fails a PR or push to `main` when any diagram is
  stale. Update with `python3 docs/architecture/tools/diagrams.py render`.

### Fixed

- Codex and Gemini operator sessions are now wired to the Remotease MCP
  tools. Before, they received the brief but no tools, so they could not
  act. Codex gets the server as per-session `-c mcp_servers.remotease.*`
  overrides (your `~/.codex/config.toml` is untouched). Gemini gets
  project settings plus `GEMINI_CLI_TRUST_WORKSPACE=true`, without which
  it never starts MCP servers in the untrusted workspace, and
  `--allowed-mcp-server-names remotease`. Operator plans can now set
  environment variables for the CLI.
- Devin operator sessions: the Remotease brief is now an always-on rule
  (`trigger: always_on`). Without it Devin filed the rule as "manual" and
  never applied it. A project `.devin/config.json` also pre-approves the
  Remotease MCP tools, so they no longer stop at a confirmation prompt
  (and fail outright in `-p` mode). Found by running the real `devin`
  CLI end to end.

### Operator mode (milestone A of docs/superpowers/specs/2026-10-10-remotease-ai-operator-design.md)

- `POST /api/shells {cli, operator: true}` + **Ask Remotease** on the
  Terminal page: launches Claude Code / Devin / Aider / Codex / Gemini in an
  isolated workspace with a generated brief (rules + capability catalog +
  platform context) and MCP wiring; Claude Code is locked to the Remotease
  MCP tools. The response and a Terminal badge say whether the CLI is
  locked, guided with its own tools, or guided only.
- MCP `tools/list` now carries `ttlMs`/`cacheScope`. Claude Code ≥ 2.1.29x
  rejected the result without them and silently dropped every Remotease
  tool (found by smoke-testing operator mode against the real CLI).

### Backlog (milestone B)

- `backlog.suggest` / `backlog.list` (agent-callable) and
  `backlog.update` / `backlog.export` (human-only) over a new `backlog`
  table (migration `0010_backlog.sql`): the operator files what
  Remotease can't do yet; repeats are deduplicated, text is sanitised and
  bounded, and secret-shaped text is refused.
- **Backlog** page: filter, mark done or dismiss, and export Markdown or
  JSON to send to the Remotease team.

### Activity log (milestone C)

- `audit.note` (agent-callable) records a plain-English summary of a
  finished task linked to the session's own jobs (migration
  `0011_audit_notes.sql`); `audit.list` (human-only) returns notes and
  audit rows.
- **Activity** page: operator notes as a timeline with job links, plus
  every capability call with its result.
- The operator brief now names `backlog.suggest` and `audit.note`
  explicitly.
- Claude Code operator sessions run with `--setting-sources local`, so the
  user's own `CLAUDE.md`, hooks and permission rules no longer leak into
  the operator; login is unaffected. The brief now sends credentials to
  Remotease's own forms (Import, Marketplace) instead of the chat.

### Operator polish (milestone D)

- **Ask Remotease** entry points: ⌘K command, empty-state buttons on
  Backlog and Activity, and an installed-app shortcut
  (`/?view=terminal&ask=1`). Each starts an operator session right away.
- `remotease backlog list | export [--format md|json] [--to FILE] |
  done | dismiss | reopen <id>`.
- Backlog and Activity: content-sized filter tabs that scroll sideways
  on phones, newest-first by time, consistent dates, aligned job links.

### UI redesign + installable app

- Full-screen installable PWA: `display_override` (window-controls
  overlay on desktop), app shortcuts (`/?view=…`), install screenshots,
  new icon set, themed `theme-color`, safe-area handling, offline notice,
  and a "fresh version ready" prompt instead of a silent service-worker swap.
- New design system: OKLCH tokens, light/dark themes with four accents
  (Iris, Moss, Coral, Ocean), self-hosted Figtree / Bricolage Grotesque /
  JetBrains Mono, fluid type scale, soft layered shadows.
- Adaptive layouts: full sidebar, icon rail, and a phone bottom tab bar
  with a More sheet; tables become cards on phones; ⌘K command palette;
  view-transition page changes; loading shimmers, status badges, callouts.

### M11 — Local VMs

- New `localvm` app: one-click deploy of a lightweight GUI VM on the
  Remotease host. Predefined spec — TinyCore Pure64 live ISO (~40 MiB,
  boots straight to a graphical desktop), 2 vCPU, 2 GiB RAM, 8 GiB
  sparse qcow2 data disk, user-mode NAT with a loopback SSH host
  forward, and a loopback VNC display.
- New capabilities: `localvm.detect` (hypervisor probe + the predefined
  spec), `localvm.deploy` (durable job: detect → sha256-pinned image
  fetch → disk → launch → record; failures clean up partial state),
  `localvm.list`/`status`/`console`, `localvm.start`/`stop`, and
  `localvm.destroy` — the only destructive capability, a `human_only`
  job parked at the `destroy` approval gate.
- Hypervisor: QEMU (`qemu-system-<arch>` + `qemu-img` on `PATH`), KVM
  when `/dev/kvm` is usable, TCG otherwise. All listeners are
  loopback-only; VM state lives under `<data-dir>/localvm/vms/<name>/`
  (0700) with the shared sha256-keyed image cache in `localvm/images/`.
- VNC over the browser: `/ws/localvm/<name>/vnc` proxies the VM's RFB
  stream through the existing ticket-authenticated WS layer (binary
  subprotocol); refused upgrades return 404 for unknown or stopped VMs.
- UI: new "Local VMs" page — detect card with the predefined defaults,
  one-click Deploy (collapsed advanced overrides), the VM table with
  live state/actions, and an in-browser noVNC console plus the native
  `vnc://`/SSH endpoints. `@novnc/novnc` loads lazily so it only ships
  when a console opens.
- Env escape hatches for tests/odd hosts: `REMOTEASE_LOCALVM_QEMU_BIN`,
  `REMOTEASE_LOCALVM_QEMU_IMG_BIN`, `REMOTEASE_LOCALVM_ACCEL`,
  `REMOTEASE_LOCALVM_ALLOW_FILE_IMAGE`. Docs in `docs/localvm.md`.

### M10 — Plugin distribution

- Signed plugin index (`plugins-index.json`): a JSON catalog of
  installable plugins signed with the same release key as `update.json`
  under the `remotease-plugin-index-v1` domain; verified before any
  field is trusted — an unverifiable index is an error, never a
  partial-trust fallback.
- New capabilities: `plugin.index` (browse the verified catalog),
  `plugin.outdated` (`outdated` on newer semver, `drifted` when the
  installed sha ≠ the index sha for the same version), and the
  `long_running` job-scoped `plugin.install` / `plugin.update` — they
  stage sha256-pinned bytes into `plugins/` and never activate;
  `plugin.consent` stays `human_only`, `plugin.update` refuses drifted
  plugins, and revoked tombstones still deny.
- CLI: `remotease plugins search|outdated|install <id>|update <id>`
  drive the catalog over the local API; `plugins install <path>.wasm`
  still works for local files.
- UI: Plugins page gains a Registry section with per-row publisher-trust
  hints, update-available badges, and drifted warnings.
- Index tooling: `scripts/plugin-index.sh` builds + signs the catalog
  from a directory of `{id}.wasm`/`{id}.wasm.sig` + a
  `plugins-index.toml` manifest; `remotease.plugin_index_url` config
  points at self-hosted catalogs. Docs in `docs/plugins.md` and
  `docs/releasing.md`.

## [0.1.0] - 2026-10-05

First tagged build — the full M1–M9 milestone arc. Entries below are
curated by milestone; per-task detail lives in `docs/superpowers/plans/`.

### M1 — Platform core + VPS harden app

- Capability registry spine: every operation is a named capability
  invoked identically by the HTTP API (Human actor) and the MCP server
  (Agent actor), with audit rows recording actor, capability, and
  input hash.
- Local control plane: `remotease serve` binds 127.0.0.1 with a bearer
  session token; embedded React UI; `remotease mcp` streamable-HTTP
  bridge for agent CLIs.
- Age-encrypted secret store referenced only by opaque `secret:`/`token:`
  refs — secret material never reaches logs, audit, or agent context.
- SQLite inventory for VPS assets and per-app KV; russh-backed SSH pool
  with trust-on-first-use host-key pinning (hard-fail on mismatch).
- Durable, approval-gated jobs: destructive mutations pause for human
  consent and survive restarts.
- In-tree `vps` app delivering the golden path: import → dry-run harden
  → approve → verify → SSH profile.
- Local agent shell: PTY sessions spawned under a managed PATH; agent
  CLIs never receive secret material.

### M2 — Wasm plugin host + SDK

- `remotease-plugin-sdk` (wasm32-wasip1 guest) and `remotease-plugins`
  (wasmtime host): plugins export `remotease_manifest`/`remotease_invoke`/
  `remotease_alloc` and reach the platform only through `remotease.*`
  host functions — no filesystem, no network, no ambient authority.
- `PluginCapability` adapters make plugin capabilities
  indistinguishable from native ones to the UI, MCP, and other plugins.
- The `vps` app migrated to the plugin boundary with an identical
  public interface (`REMOTEASE_VPS_AS_PLUGIN=1` runs the wasm twin).

### M3 — Provider marketplace

- `remotease-providers`: `ProviderAdapter` trait + DigitalOcean,
  Hetzner, and Vultr adapters, plus a bundled curated plan catalog
  (price/spec/region data usable offline).
- `provider.*` platform capabilities (`link`, `plans`, `sync`,
  `create`, `status`, `wait`, `delete`) resolve `token:*` secrets
  host-side — provider HTTP never runs inside a plugin.
- `marketplace` app: `market.search` filters the catalog and
  `market.provision` runs find → buy → import → ready as a durable
  approval-gated job. Ships native plus wasm guest twin.

### M4 — Remote-dev app

- `dev.*` capabilities turn a managed VPS into a one-click dev
  environment: `dev.setup` installs code-server as a durable job,
  `dev.open` exposes it at a loopback URL through a managed SSH local
  forward, `dev.remote_ssh` emits a `vscode://` deep link, and
  `dev.uninstall` tears down behind the approval gate.
- Generic `ssh.forward`/`ssh.forward_stop` platform primitives
  (`ForwardManager`) for managed `127.0.0.1:L → box:R` forwards.
- `dev_plugin` wasm guest twin (`REMOTEASE_DEV_AS_PLUGIN=1`).

### M5 — AI-CLI fleet manager + remote agent shells

- `clis` app: per-box install/detect/upgrade/remove of agentic CLIs
  (claude-code, codex, gemini-cli, aider), modelled on `dev.*`.
- Remote agent shells: `POST /api/shells` with `vps_id` in the JSON
  body spawns the CLI on the box with a live MCP bridge back to the
  platform, so an agent on the VPS sees the same capability spine as a
  local one.

### M6 — OS-keychain secrets, desktop shell, cross-OS packaging

- `KeyBackend` secrets trait: OS keychain via `keyring` (pure-Rust zbus
  Secret Service on Linux — no libdbus dependency) with `secrets.key`
  file fallback and write-through migration.
- `desktop/` Tauri v2 shell (own workspace, outside headless builds):
  spawns the bundled `remotease serve` sidecar, health-polls it, and
  opens a webview at its loopback URL with the session token in
  `localStorage`.
- Release workflow producing per-OS binaries and desktop bundles.

### M7 — Production polish

- `ui/` design-token component library (Button/Card/Input/Badge/
  Spinner/EmptyState/Toaster) with dark/light theming via CSS custom
  properties — no per-component hardcoded colors.
- First-run onboarding wizard, consistent notification and error UX.
- Terminal polish: search addon, reconnect banner, CLI install badges.
- `cli.bootstrap`: pinned standalone Node.js dist download (sha256
  verified) plus managed-prefix CLI install — `claude` works on a clean
  machine; spawned shells get managed PATH prepend only.
- Desktop: single-instance, window-state persistence, updater plugin
  scaffolding (config only, inactive until signing keys exist).

### M8 — Trust + hardening

- Plugin consent: a `plugin_consents` table binds `(plugin_id,
  wasm_sha256)` grants; `required_caps` activate only after human
  consent (`plugin.consent` is human_only), re-consent on content
  change, and revoke writes a tombstone that denies reinstalls.
- Single-use WebSocket tickets (`POST /api/ws-ticket`, 30s TTL, bound
  to the issuing session token) — the session token leaves the WS
  handshake entirely.
- API abuse defenses: request body-size cap and per-capability
  token-bucket rate limiting on the registry spine.
- Linode provider adapter; marketplace surfaces catalog staleness
  (`catalog_verified_at`/`stale`).
- Opt-in local-only telemetry sink (`telemetry.enabled`, default off —
  no phone-home).
- End-user docs: install, plugins+consent, troubleshooting.

### M9 — Release trust

- Build-time version stamping: `remotease version` reports
  `version (git_sha, build_date)`; public `GET /api/version`.
- Plugin signatures: ed25519 sidecar `<name>.wasm.sig`
  (`<publisher>:<base64-sig>` over `b"remotease-plugin-v1\0" ||
  wasm_bytes`) verified against a user-managed `publishers` trust
  store; `remotease plugins keygen|sign|trust` CLI. Signatures attest
  author identity only — they never bypass consent, and an
  unverifiable sig fails closed (`signature_invalid`, never
  activated). Unsigned plugins still work under normal consent.
- Signed release manifest: `SHA256SUMS` + `SHA256SUMS.sig` +
  `update.json` per tag, signed by a dedicated release keypair
  (distinct trust root from plugin publishers; pubkey committed at
  `docs/release-pubkey.txt`).
- `update.check` capability verifies the manifest signature before
  trusting any field; `remotease update` self-replaces unix binaries
  (sha256-pinned artifact, `.bak` kept, `--dry-run` supported) and
  prints manual instructions on Windows.
- This changelog, the `verify-tag` release gate, and the maintainer
  runbook in `docs/releasing.md`.
