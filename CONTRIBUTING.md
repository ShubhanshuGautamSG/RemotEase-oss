# Contributing

Thanks for helping. Bug reports, docs fixes and focused PRs are welcome.

## Prerequisites

- Rust (stable; `rust-toolchain.toml` adds the `wasm32-wasip1` target)
- Node.js **20.19+ or 22.12+** (for `ui/`)
- Linux: `sudo apt-get install -y libdbus-1-dev pkg-config`
- Optional, for end-to-end tests: Chrome/Chromium and `openssh-server`
  (see [e2e/README.md](e2e/README.md))

## Build and run

```bash
(cd ui && npm ci && npm run build)    # the UI is embedded into the binary
cargo build --release -p remotease-core --bin remotease
target/release/remotease serve --print-token
```

## Checks (CI runs the same)

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
(cd ui && npm ci && npm test && npm run build)
node e2e/run.mjs                      # browser end-to-end, see e2e/README.md
cargo deny check                      # licences + advisories
```

## Pull requests

- Keep PRs small and focused; add or update tests with behaviour changes.
- Update `CHANGELOG.md` under **Unreleased** for user-visible changes.
- Open the PR as a draft; CI runs when it is marked ready for review.
- By contributing you agree your work is licensed under the [MIT licence](LICENSE).

## Maintainers: releases

Releases are cut from tags (`vX.Y.Z`) by `.github/workflows/release.yml` and need
the `REMOTEASE_RELEASE_KEY` Actions secret to publish signed update manifests;
see [docs/releasing.md](docs/releasing.md). CI uses GitHub-hosted runners by
default (`CI_RUNNER` repository variable can override).

Security issues: see [SECURITY.md](SECURITY.md), not a public issue.
