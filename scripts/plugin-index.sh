#!/usr/bin/env bash
# Emit the signed plugin catalog for a staged catalog directory:
#
#   <dir>/<id>.wasm           — plugin bytes (sha256 is computed, never trusted);
#                             allowed only when <id> has one manifest entry
#   <dir>/<id>@<version>.wasm — per-version bytes, required for every
#                             version of a multi-release id
#   <dir>/<staged>.wasm.sig   — optional publisher sidecar "<publisher>:<b64>"
#                             (named after the exact wasm file it signs)
#   <dir>/plugins-index.toml  — entry metadata (see docs/plugins.md); the
#                             official release catalog uses index.toml
#                             instead (catalog/, see docs/releasing.md)
#
#   scripts/plugin-index.sh <catalog-dir> [--manifest <toml>] [--out <path>]
#
# Writes plugins-index.json — {"generated_at", "entries", "signature"} —
# where signature is "release:<base64-ed25519>" over
# b"remotease-plugin-index-v1\0" || the canonical JSON of generated_at +
# entries (compact, every object's keys byte-sorted — the exact byte form
# remotease_platform_caps::plugin_index::{canonical_index_json,
# verify_index} produces and checks). The index is signed with the SAME
# release key as update.json but under its own domain, so a signature can
# never be transplanted between protocols.
#
# Signing key: REMOTEASE_RELEASE_KEY holds the base64 32-byte ed25519
# seed (the format `remotease plugins keygen` writes); in CI it comes
# from the REMOTEASE_RELEASE_KEY GitHub secret, locally pass a file via
# REMOTEASE_RELEASE_KEY_FILE instead — identical to release-manifest.sh.
# The key material is reconstructed into a PKCS8 DER tempfile solely for
# openssl and removed on exit.
#
# Requirements: bash, openssl, xxd, python3 >= 3.11 (tomllib).
set -euo pipefail

CATALOG=""
MANIFEST=""
OUT=""
while [ $# -gt 0 ]; do
    case "$1" in
        --manifest)
            MANIFEST="$2"
            shift 2
            ;;
        --out)
            OUT="$2"
            shift 2
            ;;
        *)
            if [ -z "$CATALOG" ]; then
                CATALOG="$1"
            else
                echo "error: unexpected argument $1" >&2
                exit 2
            fi
            shift
            ;;
    esac
done

if [ -z "$CATALOG" ] || [ ! -d "$CATALOG" ]; then
    echo "usage: $0 <catalog-dir> [--manifest <toml>] [--out <path>]" >&2
    exit 2
fi
if [ -z "$MANIFEST" ]; then
    # plugins-index.toml stays the generic default; the official release
    # catalog (catalog/) carries its manifest as index.toml with a
    # top-level schema_version marker verify-tag.sh gates on.
    if [ -f "$CATALOG/plugins-index.toml" ]; then
        MANIFEST="$CATALOG/plugins-index.toml"
    else
        MANIFEST="$CATALOG/index.toml"
    fi
fi
OUT="${OUT:-$CATALOG/plugins-index.json}"
if [ ! -f "$MANIFEST" ]; then
    echo "error: manifest $MANIFEST not found" >&2
    exit 2
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
chmod 700 "$WORK"

# ---------------------------------------------------------------- entries
# Parse the manifest TOML, stage every entry's fields, and emit the
# canonical signing bytes: compact JSON with every object's keys
# byte-sorted — byte-identical to serde_json's to_value -> to_string
# form that canonical_index_json builds (both sort keys, neither escapes
# non-ASCII, both render ints bare). Entry fields are validated here too
# so a signed-but-invalid index is impossible to emit; verify_index
# re-checks every rule fetch-side, so the catalog stays fail-closed even
# if this script is bypassed.
python3 - "$MANIFEST" "$CATALOG" > "$WORK/canonical.json" <<'PY'
import base64
import hashlib
import json
import os
import re
import sys
import time
import tomllib

manifest_path, catalog = sys.argv[1], sys.argv[2]

ID_RE = re.compile(r"^[a-z0-9][a-z0-9-]*$")
# The official semver.org grammar — same acceptance as semver::Version.
SEMVER_RE = re.compile(
    r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)"
    r"(?:-((?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*)"
    r"(?:\.(?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*))*))?"
    r"(?:\+([0-9a-zA-Z-]+(?:\.[0-9a-zA-Z-]+)*))?$"
)
# <publisher>:<base64-ed25519> — the sidecar wire format; the publisher
# prefix must equal the entry's publisher so the catalog never credits
# an identity the signature does not attest.
SIG_RE = re.compile(r"^([^\s:]+):([A-Za-z0-9+/]+={0,2})$")

KNOWN_KEYS = {
    "id", "name", "version", "publisher", "wasm_url", "abi",
    "required_caps", "description", "homepage",
}


def fail(msg):
    print(f"error: {msg}", file=sys.stderr)
    sys.exit(1)


def field(entry, key, pid):
    if key not in entry:
        fail(f"entry {pid!r} is missing required field {key!r}")
    return entry[key]


with open(manifest_path, "rb") as f:
    doc = tomllib.load(f)
raw_entries = doc.get("entries")
if not isinstance(raw_entries, list) or not raw_entries:
    fail(f"{manifest_path} declares no [[entries]]")

seen = set()
# Entries per id — the unversioned <id>.wasm shorthand is ambiguous
# (and therefore refused) once an id stages more than one release.
id_counts = {}
for e in raw_entries:
    if isinstance(e, dict) and isinstance(e.get("id"), str):
        id_counts[e["id"]] = id_counts.get(e["id"], 0) + 1
entries = []
for e in raw_entries:
    if not isinstance(e, dict):
        fail("each [[entries]] item must be a table")
    unknown = set(e) - KNOWN_KEYS
    if unknown:
        fail(f"entry {e.get('id', '?')!r} has unknown keys: {sorted(unknown)}")

    pid = field(e, "id", "?")
    if not isinstance(pid, str) or not ID_RE.match(pid):
        fail(f"entry id {pid!r} is not [a-z0-9][a-z0-9-]*")

    name = field(e, "name", pid)
    description = field(e, "description", pid)
    if not isinstance(name, str) or not name.strip():
        fail(f"entry {pid!r} name must be a non-empty string")
    if not isinstance(description, str) or not description.strip():
        fail(f"entry {pid!r} description must be a non-empty string")

    version = field(e, "version", pid)
    if not isinstance(version, str) or not SEMVER_RE.match(version):
        fail(f"entry {pid!r} version {version!r} is not semver")

    # Dedup on (id, version): the registry renders one row per catalog
    # entry and resolve_entry picks the highest semver, so an id may
    # appear once per distinct version — never twice at the same one.
    key = (pid, version)
    if key in seen:
        fail(f"duplicate entry {pid!r}@{version!r}")
    seen.add(key)

    publisher = field(e, "publisher", pid)
    if (
        not isinstance(publisher, str)
        or not publisher
        or publisher.strip() != publisher
        or ":" in publisher
    ):
        fail(f"entry {pid!r} publisher name is invalid")

    wasm_url = field(e, "wasm_url", pid)
    if (
        not isinstance(wasm_url, str)
        or not wasm_url.startswith("https://")
        or len(wasm_url) <= len("https://")
        or any(
            c.isspace() or ord(c) < 0x20 or 0x7F <= ord(c) <= 0x9F for c in wasm_url
        )
    ):
        fail(f"entry {pid!r} wasm_url is not https")

    abi = field(e, "abi", pid)
    if not isinstance(abi, int) or isinstance(abi, bool) or not 0 <= abi <= 0xFFFFFFFF:
        fail(f"entry {pid!r} abi must be a u32")

    required_caps = e.get("required_caps", [])
    if not isinstance(required_caps, list) or not all(
        isinstance(c, str) for c in required_caps
    ):
        fail(f"entry {pid!r} required_caps must be a list of strings")

    homepage = e.get("homepage")
    if homepage is not None and not isinstance(homepage, str):
        fail(f"entry {pid!r} homepage must be a string")

    # Version-scoped staging wins so one directory can carry several
    # releases of a plugin. The unversioned <id>.wasm shorthand is only
    # valid when the id has a single manifest entry — otherwise a
    # missing scoped artifact would silently sign another version's
    # bytes into this entry's row.
    wasm_path = os.path.join(catalog, f"{pid}@{version}.wasm")
    if not os.path.isfile(wasm_path):
        if id_counts.get(pid, 0) > 1:
            fail(
                f"entry {pid!r}@{version!r} has no {pid}@{version}.wasm"
                f" staged in {catalog} — {pid!r} publishes {id_counts[pid]}"
                " versions, so every entry needs a version-scoped artifact"
            )
        wasm_path = os.path.join(catalog, f"{pid}.wasm")
    if not os.path.isfile(wasm_path):
        fail(
            f"entry {pid!r}@{version!r} has no {pid}@{version}.wasm or"
            f" {pid}.wasm staged in {catalog}"
        )
    with open(wasm_path, "rb") as f:
        wasm_sha256 = hashlib.sha256(f.read()).hexdigest()

    # The sidecar is named after the exact wasm file hashed — never
    # borrowed across files, or a stale sig could land on new bytes and
    # flip the entry to signature_invalid.
    sig = ""
    sig_path = wasm_path + ".sig"
    if os.path.isfile(sig_path):
        with open(sig_path, encoding="utf-8") as f:
            sig = f.read().strip()
        m = SIG_RE.match(sig)
        if not m:
            fail(f"{sig_path} is not <publisher>:<base64-sig>")
        if m.group(1) != publisher:
            fail(
                f"{sig_path} is signed as {m.group(1)!r} but the manifest"
                f" credits {publisher!r} — the catalog must not misattribute"
            )
        try:
            sig_bytes = base64.b64decode(m.group(2), validate=True)
        except ValueError:
            sig_bytes = b""
        if len(sig_bytes) != 64:
            fail(f"{sig_path} signature is not base64 of an ed25519 sig")

    entry = {
        "id": pid,
        "name": name,
        "version": version,
        "publisher": publisher,
        "wasm_url": wasm_url,
        "wasm_sha256": wasm_sha256,
        "sig": sig,
        "abi": abi,
        "required_caps": required_caps,
        "description": description,
    }
    if homepage is not None:
        entry["homepage"] = homepage
    entries.append(entry)

entries.sort(key=lambda e: e["id"])

# Canonical signing bytes: compact JSON, every object's keys byte-sorted,
# non-ASCII unescaped, NO trailing newline — byte-identical to
# canonical_index_json(generated_at, entries) on the Rust side.
canonical = {"entries": entries, "generated_at": int(time.time())}
sys.stdout.write(
    json.dumps(canonical, separators=(",", ":"), sort_keys=True, ensure_ascii=False)
)
PY

if [ ! -s "$WORK/canonical.json" ]; then
    echo "error: manifest produced no canonical index" >&2
    exit 1
fi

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

printf 'remotease-plugin-index-v1\0' > "$WORK/message"
cat "$WORK/canonical.json" >> "$WORK/message"
SIG="$(openssl pkeyutl -sign -rawin -inkey "$WORK/release-key.der" -keyform DER -in "$WORK/message" | base64 | tr -d '\n')"

# ---------------------------------------------------------------- emit
# Same canonical object plus the signature field; key order in the file
# is irrelevant — verify_index re-canonicalizes before verifying.
python3 - "$WORK/canonical.json" "release:$SIG" > "$OUT" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as f:
    doc = json.load(f)
doc["signature"] = sys.argv[2]
print(json.dumps(doc, separators=(",", ":"), sort_keys=True, ensure_ascii=False))
PY

echo "==> wrote $OUT"
