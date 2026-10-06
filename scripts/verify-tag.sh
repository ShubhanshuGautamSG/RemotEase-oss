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

echo "tag v${TAG} matches workspace version ${VERSION} and CHANGELOG.md covers it"
