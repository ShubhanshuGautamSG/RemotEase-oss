#!/usr/bin/env bash
# Emit the signed release manifest for a staged dist/:
#
#   SHA256SUMS     — "<sha256>  <name>" per artifact, LC_ALL=C sorted
#   SHA256SUMS.sig — base64 ed25519 over b"remotease-release-v1\0" ||
#                    "<version>\n<tag>\n" || SHA256SUMS (version and tag
#                    are signed — a tampered field fails verification)
#   update.json    — {"version","tag","sha256sums":{name:sha},"signature"}
#
# `update.check` / `remotease update` verify SHA256SUMS.sig against the
# committed pubkey (docs/release-pubkey.txt, RELEASE_PUBKEY in
# remotease-platform-caps::update) BEFORE trusting any update.json field.
#
#   scripts/release-manifest.sh <dist-dir> [--tag vX.Y.Z]
#
# Signing key: REMOTEASE_RELEASE_KEY holds the base64 32-byte ed25519
# seed (the format `remotease plugins keygen` writes) — a distinct trust
# root from plugin publisher keys. In CI it comes from the
# REMOTEASE_RELEASE_KEY GitHub secret; locally pass a file via
# REMOTEASE_RELEASE_KEY_FILE instead. The key material is reconstructed
# into a PKCS8 DER tempfile solely for openssl and removed on exit.
#
# Generate a fresh pair with:
#   openssl genpkey -algorithm ed25519 -out release-key.pem
#   openssl pkey -in release-key.pem -outform DER | tail -c 32 | base64   # -> GH secret
#   openssl pkey -in release-key.pem -pubout -outform DER | tail -c 32 | base64  # -> docs/release-pubkey.txt
set -euo pipefail

DIST=""
TAG=""
while [ $# -gt 0 ]; do
    case "$1" in
        --tag)
            TAG="$2"
            shift 2
            ;;
        *)
            if [ -z "$DIST" ]; then
                DIST="$1"
            else
                echo "error: unexpected argument $1" >&2
                exit 2
            fi
            shift
            ;;
    esac
done

if [ -z "$DIST" ] || [ ! -d "$DIST" ]; then
    echo "usage: $0 <dist-dir> [--tag vX.Y.Z]" >&2
    exit 2
fi

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION="$(awk '/^\[workspace\.package\]/{f=1} f && /^version = "/{gsub(/"/, "", $3); print $3; exit}' "$ROOT/Cargo.toml")"
if [ -z "$VERSION" ]; then
    echo "error: could not read workspace version from Cargo.toml" >&2
    exit 1
fi
if [ -z "$TAG" ]; then
    TAG="v$VERSION"
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
chmod 700 "$WORK"

# ---------------------------------------------------------------- SHA256SUMS
# One "<sha>  <name>" line per shipped artifact, byte-sorted — the exact
# canonical text remotease-platform-caps::update::sha256sums_text
# rebuilds from update.json's sha256sums object.
SUMS="$DIST/SHA256SUMS"
: > "$WORK/sums.unsorted"
for f in "$DIST"/*; do
    [ -f "$f" ] || continue
    name="$(basename "$f")"
    case "$name" in
        SHA256SUMS|SHA256SUMS.sig|update.json) continue ;;
    esac
    # Names feed a JSON object verbatim — keep them plain filenames.
    case "$name" in
        *[!A-Za-z0-9._-]*)
            echo "error: artifact name $name is not [A-Za-z0-9._-]" >&2
            exit 1
            ;;
    esac
    if command -v sha256sum >/dev/null 2>&1; then
        sha="$(sha256sum "$f" | cut -d' ' -f1)"
    else
        sha="$(shasum -a 256 "$f" | cut -d' ' -f1)"
    fi
    printf '%s  %s\n' "$sha" "$name" >> "$WORK/sums.unsorted"
done
if [ ! -s "$WORK/sums.unsorted" ]; then
    echo "error: no artifacts in $DIST" >&2
    exit 1
fi
LC_ALL=C sort "$WORK/sums.unsorted" > "$SUMS"
echo "==> wrote $SUMS"

# ---------------------------------------------------------------- sign
if [ -n "${REMOTEASE_RELEASE_KEY_FILE:-}" ]; then
    SEED_B64="$(tr -d '[:space:]' < "$REMOTEASE_RELEASE_KEY_FILE")"
elif [ -n "${REMOTEASE_RELEASE_KEY:-}" ]; then
    SEED_B64="$(printf '%s' "$REMOTEASE_RELEASE_KEY" | tr -d '[:space:]')"
else
    echo "error: REMOTEASE_RELEASE_KEY (base64 seed) or REMOTEASE_RELEASE_KEY_FILE required" >&2
    exit 1
fi

# ed25519 PKCS8 DER = fixed 16-byte prefix + 32-byte seed — rebuild the
# private key openssl needs without storing key material anywhere else.
printf '302e020100300506032b657004220420' | xxd -r -p > "$WORK/release-key.der"
printf '%s' "$SEED_B64" | base64 -d >> "$WORK/release-key.der"
if [ "$(wc -c < "$WORK/release-key.der" | tr -d ' ')" != "48" ]; then
    echo "error: REMOTEASE_RELEASE_KEY is not a 32-byte base64 ed25519 seed" >&2
    exit 1
fi

printf 'remotease-release-v1\0' > "$WORK/message"
# version and tag are part of the signed payload — same canonical text
# remotease-platform-caps::update::manifest_text rebuilds.
printf '%s\n%s\n' "$VERSION" "$TAG" >> "$WORK/message"
cat "$SUMS" >> "$WORK/message"
SIG="$(openssl pkeyutl -sign -rawin -inkey "$WORK/release-key.der" -keyform DER -in "$WORK/message" | base64 | tr -d '\n')"
printf '%s\n' "$SIG" > "$DIST/SHA256SUMS.sig"
echo "==> wrote $DIST/SHA256SUMS.sig"

# ---------------------------------------------------------------- update.json
{
    printf '{"version":"%s","tag":"%s","sha256sums":{' "$VERSION" "$TAG"
    first=1
    while read -r sha name; do
        [ -n "$sha" ] || continue
        if [ "$first" -eq 0 ]; then
            printf ','
        fi
        first=0
        printf '"%s":"%s"' "$name" "$sha"
    done < "$SUMS"
    printf '},"signature":"%s"}\n' "$SIG"
} > "$DIST/update.json"
echo "==> wrote $DIST/update.json"
