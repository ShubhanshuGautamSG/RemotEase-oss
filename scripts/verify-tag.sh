#!/usr/bin/env bash
# Release gate: fail when the pushed tag does not match the workspace
# version — the tag IS the version users download and `remotease update`
# reports, so a vX.Y.Z tag over a different Cargo.toml version ships a
# binary that lies about its own identity — or when CHANGELOG.md has no
# `## [X.Y.Z]` section for that version (a tag without release notes).
#
#   scripts/verify-tag.sh [tag]     # tag defaults to $GITHUB_REF_NAME
#
# Exits 0 when tag vX.Y.Z == [workspace.package].version, nonzero
# otherwise (and when there is no tag, e.g. workflow_dispatch runs —
# the gate only applies to tag pushes).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

TAG="${1:-${GITHUB_REF_NAME:-}}"
if [ -z "$TAG" ]; then
    echo "error: no tag — pass one or set GITHUB_REF_NAME (gate applies to tag pushes only)" >&2
    exit 2
fi
case "$TAG" in
    v*) TAG="${TAG#v}" ;;
    *)
        echo "error: tag '$TAG' is not a v* release tag" >&2
        exit 1
        ;;
esac

VERSION="$(awk '/^\[workspace\.package\]/{f=1} f && /^version = "/{gsub(/"/, "", $3); print $3; exit}' "$ROOT/Cargo.toml")"
if [ -z "$VERSION" ]; then
    echo "error: could not read workspace version from Cargo.toml" >&2
    exit 1
fi

if [ "$TAG" != "$VERSION" ]; then
    echo "error: tag v${TAG} does not match Cargo.toml workspace version ${VERSION}" >&2
    echo "       bump [workspace.package].version (and CHANGELOG.md) or retag" >&2
    exit 1
fi

if ! grep -q "^## \[${VERSION}\]" "$ROOT/CHANGELOG.md"; then
    echo "error: CHANGELOG.md has no '## [${VERSION}]' section —" >&2
    echo "       move Unreleased entries into one before tagging" >&2
    exit 1
fi

# When a plugin catalog ships, every [[entries]] version must be semver
# and every abi must equal the host's ABI_VERSION — a release whose
# index no guest can satisfy is worse than none. plugin-index.sh
# re-checks all of this at sign time too; gating here catches a broken
# catalog before the build matrix spins up.
MANIFEST="$ROOT/catalog/plugins-index.toml"
if [ -f "$MANIFEST" ]; then
    ABI="$(sed -n 's/^pub const ABI_VERSION: u32 = \([0-9]*\);/\1/p' \
        "$ROOT/crates/remotease-plugin-abi/src/lib.rs" | head -1)"
    if [ -z "$ABI" ]; then
        echo "error: could not read ABI_VERSION from remotease-plugin-abi" >&2
        exit 1
    fi
    python3 - "$MANIFEST" "$ABI" <<'PY'
import re
import sys
import tomllib

manifest_path, abi = sys.argv[1], int(sys.argv[2])

SEMVER_RE = re.compile(
    r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)"
    r"(?:-((?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*)"
    r"(?:\.(?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*))*))?"
    r"(?:\+([0-9a-zA-Z-]+(?:\.[0-9a-zA-Z-]+)*))?$"
)

with open(manifest_path, "rb") as f:
    entries = tomllib.load(f).get("entries") or []
if not entries:
    print(f"error: {manifest_path} declares no [[entries]]", file=sys.stderr)
    sys.exit(1)
for e in entries:
    pid = e.get("id", "?")
    version = e.get("version", "")
    if not isinstance(version, str) or not SEMVER_RE.match(version):
        print(f"error: catalog entry {pid!r} version {version!r} is not semver",
              file=sys.stderr)
        sys.exit(1)
    if e.get("abi") != abi:
        print(f"error: catalog entry {pid!r} abi {e.get('abi')!r} does not match"
              f" remotease_plugin_abi::ABI_VERSION {abi} — a guest built on a"
              f" different ABI revision cannot run under this host",
              file=sys.stderr)
        sys.exit(1)
print(f"catalog: {len(entries)} entrie(s) semver + abi {abi} verified")
PY
fi

echo "tag v${TAG} matches workspace version ${VERSION} and CHANGELOG.md covers it"
