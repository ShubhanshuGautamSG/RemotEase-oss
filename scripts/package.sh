#!/usr/bin/env bash
# Build a release bundle for one target triple:
#   remotease[.exe] + plugins/*.wasm + docs/ + README.md
#
#   scripts/package.sh [target-triple]          build + stage + dist/*.tar.gz
#   scripts/package.sh --stage [target-triple]  build + stage only
#
# The --stage mode is for the release workflow's Windows leg: the script
# runs under Git Bash to build and stage, then CI's Compress-Archive step
# emits the .zip (bash-side zipping is not supported here).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

ARCHIVE=1
if [ "${1:-}" = "--stage" ]; then
    ARCHIVE=0
    shift
fi

TRIPLE="${1:-$(rustc -vV | sed -n 's/^host: //p')}"
VERSION="$(awk '/^\[workspace\.package\]/{f=1} f && /^version = "/{gsub(/"/, "", $3); print $3; exit}' Cargo.toml)"
if [ -z "$TRIPLE" ] || [ -z "$VERSION" ]; then
    echo "error: could not determine target triple or workspace version" >&2
    exit 1
fi

BUNDLE="remotease-${VERSION}-${TRIPLE}"
STAGE="stage/${BUNDLE}"

# Package name is remotease-core; the shipped binary is `remotease`.
echo "==> cargo build --release --target ${TRIPLE} -p remotease-core --bin remotease"
cargo build --release --target "$TRIPLE" -p remotease-core --bin remotease

GUESTS="remotease-app-vps vps_plugin
remotease-app-marketplace market_plugin
remotease-app-dev dev_plugin
remotease-app-clis clis_plugin
remotease-app-herdr herdr_plugin"

echo "==> cargo build --release --target wasm32-wasip1 (plugin guests)"
echo "$GUESTS" | while read -r pkg bin; do
    cargo build --release --target wasm32-wasip1 -p "$pkg" --bin "$bin"
done

echo "==> staging ${BUNDLE}"
rm -rf "$STAGE"
mkdir -p "$STAGE/plugins" "$STAGE/docs"

EXE="remotease"
if [ -f "target/${TRIPLE}/release/remotease.exe" ]; then
    EXE="remotease.exe"
fi
cp "target/${TRIPLE}/release/${EXE}" "$STAGE/"
chmod +x "$STAGE/${EXE}" 2>/dev/null || true

echo "$GUESTS" | while read -r _ bin; do
    cp "target/wasm32-wasip1/release/${bin}.wasm" "$STAGE/plugins/"
done

cp README.md "$STAGE/"
cp docs/*.md "$STAGE/docs/"

if [ "$ARCHIVE" -eq 1 ]; then
    mkdir -p dist
    tar -czf "dist/${BUNDLE}.tar.gz" -C stage "$BUNDLE"
    echo "==> wrote dist/${BUNDLE}.tar.gz"
else
    echo "==> staged at ${STAGE}"
fi
