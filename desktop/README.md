# remotease-desktop

Tauri v2 shell around `remotease serve`: finds the platform binary, spawns it,
health-polls its loopback API, then opens a webview on the embedded UI with the
session token seeded into `localStorage`.

Layout: `src/serve.rs` is the library (spawn/health-poll/binary-discovery, no
`tauri` imports) and `src/main.rs` is the tauri binary behind the non-default
`ui` feature, so tests run headless:

```sh
cargo test --manifest-path desktop/Cargo.toml
```

## Building the app (`--features ui`)

`tauri.conf.json` declares `bundle.externalBin: ["remotease"]`, which
tauri-build resolves to `desktop/remotease-<target-triple>` **at codegen time**.
On a clean checkout that file doesn't exist and `cargo check`/`cargo build
--features ui` fails with `resource path remotease-<triple> doesn't exist`.

Stage the sidecar first:

```sh
desktop/stage-sidecar.sh          # builds remotease (debug) and copies it into place
```

Then on Linux install the webview deps once:

```sh
sudo apt-get install -y libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev
```

and build:

```sh
cargo build --manifest-path desktop/Cargo.toml --features ui
```

The staged `remotease-<triple>` is a build artifact (gitignored);
`tauri build` re-stages it when packaging.
