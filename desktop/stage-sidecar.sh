#!/usr/bin/env bash
# Stage the `remotease` sidecar that desktop/tauri.conf.json's
# `bundle.externalBin: ["remotease"]` expects at
# `desktop/remotease-<target-triple>[.exe]`.
#
# tauri-build validates externalBin at codegen time, so
# `cargo check|build --features ui` fails on a clean checkout
# ("resource path remotease-<triple> doesn't exist") until this file
# exists. Run once per checkout, and again whenever the remotease binary
# is rebuilt:
#
#   desktop/stage-sidecar.sh            # stages target/debug/remotease
#   desktop/stage-sidecar.sh release    # stages target/release/remotease
#
# The staged file is a build artifact and gitignored (desktop/.gitignore
# `/remotease-*`); `tauri build` replaces it when packaging.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/.." && pwd)"
profile="${1:-debug}"

triple="$(rustc -vV | sed -n 's/^host: //p')"
[ -n "$triple" ] || { echo "could not determine rustc host triple" >&2; exit 1; }

cargo_args=(--manifest-path "$root/Cargo.toml" -p remotease-core)
[ "$profile" = "release" ] && cargo_args+=(--release)
cargo build "${cargo_args[@]}"

src="$root/target/$profile/remotease"
dest="$here/remotease-$triple"
case "$triple" in
  *windows*) src="$src.exe"; dest="$dest.exe" ;;
esac
[ -f "$src" ] || { echo "built binary not found: $src" >&2; exit 1; }

cp "$src" "$dest"
chmod +x "$dest" 2>/dev/null || true
echo "staged sidecar: $dest"
