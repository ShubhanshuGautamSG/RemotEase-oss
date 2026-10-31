# Desktop shell — `remotease-desktop`

`remotease-desktop` is a Tauri v2 shell around `remotease serve`: the
same loopback web UI you get from running the binary, in a native window
with a tray icon. It adds no new API surface — the webview loads the
same `http://127.0.0.1:<bind>` URL the CLI prints, authenticated by the
same session token.

## What it does at launch

1. **Finds the platform binary** — a bundled `remotease-<target-triple>`
   sidecar first (packaged installs), then `remotease` next to the app
   binary, then a PATH scan.
2. **Spawns `remotease --print-token --data-dir <home>/.remotease
   serve`** and reads the `session token:` / `listening on` markers off
   its stdout. The token is never logged and never put in a URL.
3. **Health-polls `http://127.0.0.1:<bind>/api/health`** for up to 30s.
4. **Opens the window** on that URL with an initialization script that
   seeds `localStorage["remotease.session_token"]` — the key
   `ui/src/api.ts` already reads, so the token never travels in a URL.

If no binary is found, or `serve` fails to boot, the app opens a plain
`data:` error page naming the problem — with the child's last ~50 output
lines attached, session token redacted — instead of a blank window.

## Tray and lifecycle

The tray icon remains in the macOS menu bar (and the platform tray on
other systems) while the main window is hidden. Its menu offers **Show
Remotease**, **Refresh GUI**, **Restart Backend**, **Restart All**, and
**Quit**. GUI refresh reloads the current webview; backend restart starts
a fresh `serve` process and recreates the webview with its new URL and
session token. Restart All restarts both together.

Closing the window hides it and leaves `serve` running, so an installed
PWA can continue using the backend and the tray can reopen the GUI.
Choosing **Quit** exits the app and gracefully interrupts the managed
backend, which drains its managed SSH forwards before exiting. The
`RunEvent::ExitRequested`/`Exit` handlers also perform the same idempotent
shutdown; if the child does not exit within five seconds, the shell kills
and reaps it. The child is spawned with `kill_on_drop` as a final safeguard.

## Instance, window state, and updates

- **Single instance** — `tauri-plugin-single-instance` is registered
  first, before `setup` spawns `serve`, so a second launch can never
  start a second server: it focuses the existing window, recreating it
  from the managed child if it was destroyed.
- **Window state** — `tauri-plugin-window-state` persists size,
  position, and maximized across launches. `VISIBLE` is deliberately
  excluded (a window hidden when the state was written must not come
  back invisible) and the fixed-size error page is denylisted.
- **Updater — scaffolding only, disabled by default** —
  `tauri-plugin-updater` is wired but inert: `plugins.updater.active`
  in `tauri.conf.json` stays `false` until signing keys are provisioned
  in release CI (`TAURI_SIGNING_PRIVATE_KEY` / `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`).
  The `pubkey` in the config is a placeholder — the real minisign public
  key is embedded at signing time and is never committed. `endpoints`
  already points at the GitHub release `latest.json` asset; nothing
  invokes the updater commands while `active` is `false`.

## Data and logs

| OS | Data dir | Keychain store (`secrets.backend`) |
|---|---|---|
| Linux | `~/.remotease` | Secret Service (gnome-keyring / KWallet) |
| macOS | `~/.remotease` | Keychain |
| Windows | `%USERPROFILE%\.remotease` | Credential Manager |

The desktop app passes the **same data dir the CLI uses by default**, so
`config.json`, `remotease.db`, `secrets/`, `secrets.key`, `plugins/`,
and `job-logs/` are shared between the two — an install that already ran
`remotease serve` keeps working unchanged, including its `secrets.key`.

`remotease serve` writes its tracing logs to stdout/stderr. The shell
keeps only a bounded in-memory tail of that output for the boot-error
page — nothing is persisted to a log file. For full logs run
`remotease serve` in a terminal (`RUST_LOG=remotease=debug` for more).

## Building it

`desktop/` is its own Cargo workspace — outside the root workspace globs
and listed in the root `exclude` — so headless `cargo build --workspace`
never pulls webview deps. The library root `src/serve.rs` holds all the
spawn/health-poll/binary-discovery logic with no `tauri` imports and
tests headless:

```bash
cargo test --manifest-path desktop/Cargo.toml
```

The windowed binary lives behind the non-default `ui` feature and needs
the sidecar staged first — tauri-build validates `bundle.externalBin:
["remotease"]` at codegen time:

```bash
desktop/stage-sidecar.sh            # builds remotease + copies it into place

# Linux only, once — the webview/gtk dev libraries:
sudo apt-get install -y libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev

cargo build --manifest-path desktop/Cargo.toml --features ui
```

## Packaging

`.github/workflows/release.yml` — runs on `v*` tags and manual dispatch
with two jobs per OS (ubuntu/windows/macos-latest):

- **`binary`** — `scripts/package.sh` builds `remotease` plus the
  `wasm32-wasip1` plugin guests and emits
  `dist/remotease-<version>-<triple>.tar.gz` (a `.zip` on Windows, via
  `Compress-Archive` after `package.sh --stage`).
- **`desktop`** — `tauri-apps/tauri-action` bundles this shell with the
  release `remotease` staged as its sidecar (`bundle.targets: "all"`:
  `.deb`/`.rpm`/`.AppImage` on Linux, `.app`/`.dmg` on macOS,
  `.msi`/`.exe` installers on Windows) under
  `desktop/target/release/bundle/`.

On tag pushes both jobs attach their artifacts to the GitHub release via
`softprops/action-gh-release`.

Locally, `scripts/package.sh [target-triple]` produces the same binary
tarball, and `desktop/stage-sidecar.sh release` followed by
`cargo build --manifest-path desktop/Cargo.toml --features ui --release`
produces the app binary the bundles wrap.
