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
#
# Catalog gate: when catalog/index.toml is staged (the signed plugin
# catalog scripts/plugin-index.sh publishes next to update.json), every
# [[entries]] version must be semver and the manifest's schema_version
# must equal the workspace's supported plugin ABI
# (remotease_plugin_abi::ABI_VERSION) — a release ships a catalog only
# the matching binaries can read. Requires python3 >= 3.11 (tomllib)
# when the catalog exists; the gate is skipped entirely without one.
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

# ------------------------------------------------------- plugin catalog
# Dormant until the first plugin is staged under catalog/ — a release
# without catalog inputs skips cleanly.
if [ -f "$ROOT/catalog/index.toml" ]; then
    ABI_VERSION="$(grep -oE 'pub const ABI_VERSION: u32 = [0-9]+' \
        "$ROOT/crates/remotease-plugin-abi/src/lib.rs" | grep -oE '[0-9]+$')"
    if [ -z "$ABI_VERSION" ]; then
        echo "error: could not read remotease_plugin_abi::ABI_VERSION" >&2
        exit 1
    fi
    python3 - "$ROOT/catalog/index.toml" "$ABI_VERSION" <<'PY'
import re
import sys
import tomllib

index_path, abi_version = sys.argv[1], sys.argv[2]

# Official semver.org grammar — same acceptance as semver::Version and
# the entry check in scripts/plugin-index.sh.
SEMVER_RE = re.compile(
    r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)"
    r"(?:-((?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*)"
    r"(?:\.(?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*))*))?"
    r"(?:\+([0-9a-zA-Z-]+(?:\.[0-9a-zA-Z-]+)*))?$"
)


def fail(msg):
    print(f"error: {msg}", file=sys.stderr)
    sys.exit(1)


with open(index_path, "rb") as f:
    doc = tomllib.load(f)

schema_version = doc.get("schema_version")
if not isinstance(schema_version, int) or isinstance(schema_version, bool):
    fail(f"{index_path} is missing schema_version = <int>")
if str(schema_version) != abi_version:
    fail(
        f"catalog schema_version {schema_version} does not match the "
        f"workspace's supported plugin ABI {abi_version} — rebuild the "
        f"catalog with the plugin ABI this release ships"
    )

entries = doc.get("entries") or []
for e in entries:
    version = e.get("version") if isinstance(e, dict) else None
    if not isinstance(version, str) or not SEMVER_RE.match(version):
        fail(f"catalog entry {e.get('id', '?')!r} version {version!r} is not semver")

print(f"catalog/index.toml ok: {len(entries)} entries, schema_version {schema_version}")
PY
fi

echo "tag v${TAG} matches workspace version ${VERSION} and CHANGELOG.md covers it"
