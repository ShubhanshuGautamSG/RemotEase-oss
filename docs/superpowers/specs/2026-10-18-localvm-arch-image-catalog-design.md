# Local VM — Arch-Aware Image Catalog Design

Date: 2026-10-18
Status: Approved
Branch: `localvm-fix-command`

## 1. Intent

`localvm.deploy` currently has exactly one predefined image
(`DEFAULT_IMAGE_URL`, TinyCore Pure64, x86_64-only). On an aarch64 host,
deploying with no `image_url` override hard-fails at the capability's
`run()` with:

> the default image is x86_64-only; on an aarch64 host pass an arm64
> qcow2 via image_url (and image_sha256)

forcing every arm64 user (Apple Silicon Macs, arm64 Linux) to go find
their own image, host it, and hand-compute a sha256 before they can use
the one-click flow at all. This milestone replaces the single hardcoded
default with a small **pinned image catalog**, keyed by id, so:

- the default image resolution picks an entry that actually boots on the
  host's detected arch, instead of erroring,
- the UI's advanced panel offers a dropdown of known-good images
  filtered to the host's arch (not a blind free-text URL field) while
  still allowing a fully custom `image_url`/`image_sha256` override.

## 2. Catalog contents

Candidates were researched for the "boots immediately, no installer, no
cloud-init" constraint (req'd for a true one-click flow) with a real,
versioned download URL and a verifiable published SHA256, for both
x86_64 and aarch64. Most historically-assumed candidates (TinyCore arm
build, Debian live aarch64, Puppy, antiX, Slax, Raspbian-as-generic-QEMU-image)
do not exist or don't meet the constraint on aarch64. Two verified
cross-arch families remain: Alpine `virt` (console, ~50MB) and Void Linux
live `xfce` (GUI desktop, ~950MB). TinyCore Pure64 stays as the x86_64
GUI entry since it already has a working pin.

Final catalog (5 entries):

| id | arch | kind | boot | approx size | url | sha256 source |
|---|---|---|---|---|---|---|
| `tinycore-desktop` | x86_64 | iso | gui | 42 MB | existing `DEFAULT_IMAGE_URL` (unchanged) | existing pin (unchanged) |
| `alpine-virt-x86_64` | x86_64 | iso | console | ~55 MB | `https://dl-cdn.alpinelinux.org/alpine/v3.24/releases/x86_64/alpine-virt-3.24.2-x86_64.iso` | published `.sha256` sibling (pinned at write time) |
| `void-xfce-x86_64` | x86_64 | iso | gui | ~950 MB | `https://repo-default.voidlinux.org/live/current/void-live-x86_64-20250202-xfce.iso` | published `sha256sum.txt` (pinned at write time) |
| `alpine-virt-aarch64` | aarch64 | iso | console | ~55 MB | `https://dl-cdn.alpinelinux.org/alpine/v3.24/releases/aarch64/alpine-virt-3.24.2-aarch64.iso` | published `.sha256` sibling (pinned at write time) |
| `void-xfce-aarch64` | aarch64 | iso | gui | ~950 MB | `https://repo-default.voidlinux.org/live/current/void-live-aarch64-20250202-xfce.iso` | published `sha256sum.txt` (pinned at write time) |

**New auto-default on aarch64:** `alpine-virt-aarch64` — smallest, boots
fastest under the TCG emulation this host already reported, console-only
is an acceptable trade for "deploy just works" instead of erroring.
x86_64's auto-default stays `tinycore-desktop` (no behavior change for
existing x86_64 users).

Each catalog entry is a `struct CatalogImage { id, arch, kind (Iso),
boot: "gui"|"console", url, sha256, label, size_mb }` in `core.rs`, in a
`pub const CATALOG: &[CatalogImage]` (static array, not loaded from
disk/network — same "pinned, deliberate bump" philosophy as today's
single default).

Actual SHA256 values will be fetched (not guessed) as part of
implementation, immediately before pinning, since Alpine/Void point
releases are periodically rotated off their mirrors — the plan task for
adding each catalog entry includes a step to re-fetch and verify the
checksum at implementation time rather than trusting the research
snapshot.

## 3. Resolution behavior change

Today (`core.rs::parse`/`validate`): `image_url` defaults to
`DEFAULT_IMAGE_URL` unconditionally; `deploy.rs::run()` then hard-errors
if `ARCH == aarch64 && image_url == DEFAULT_IMAGE_URL`.

New behavior:

- Input gains an optional `image` field (catalog id, e.g.
  `"alpine-virt-aarch64"`) alongside the existing `image_url`/
  `image_sha256` override pair. Precedence: `image_url` (explicit
  override) wins if present; else `image` (explicit catalog pick) wins if
  present and valid for the resolving host's arch; else the default is
  the catalog entry where `arch == this host's arch && id` is the
  existing per-arch default (`tinycore-desktop` for x86_64,
  `alpine-virt-aarch64` for aarch64).
- `image` referencing a catalog id whose `arch` doesn't match the host's
  detected arch is a validation error (`CoreError::invalid`), same
  class of error as today's bad `image_sha256`/`cpus`/etc. input —
  this replaces today's deploy-time hard error with a clear pre-deploy
  one, and guards against the UI-bypass case (manual API call with the
  wrong id).
- The deploy.rs x86_64-only hard check is deleted — arch/image agreement
  is now enforced once, in resolution, not duplicated at deploy time.
- `image_sha256` for a resolved catalog pick (default or explicit
  `image`) is always the catalog's pinned value, same as today's
  "default image is always pinned" rule.

## 4. Capability schema changes

- `localvm.detect`'s result schema gains `images: array` — the full
  catalog, each entry `{id, arch, kind, boot, label, size_mb}` (no url/
  sha256 — those are server-side only, not needed by a client picking an
  id). Existing `defaults.image_url`/`defaults.image_sha256` continue to
  reflect whichever entry is the per-arch default, now computed from the
  catalog instead of the single constant.
- `localvm.deploy`'s input schema gains `"image": {"type": "string",
  "description": "catalog image id — see localvm.detect's images list"}`.
- No fields are removed; `image_url`/`image_sha256` keep their existing
  schema entries and semantics as the override escape hatch.

## 5. UI changes (`ui/src/pages/Vms.tsx`, `ui/src/api.ts`)

- `LocalVmDetect` gains `images: LocalVmImage[]` where `LocalVmImage =
  {id: string; arch: string; kind: string; boot: 'gui'|'console'; label:
  string; size_mb: number}`.
- `LocalVmDeployInput` gains optional `image?: string`.
- Advanced panel: the existing free-text "Image URL (https)" input is
  kept (for real overrides) but a new `<select>` labeled "Image" is added
  above it, populated from `detect.images.filter(i => i.arch ===
  detect.arch)`, each option showing `label` + `(gui|console, N MB)`.
  Selecting an option sets `form.image` and clears `form.image_url`/
  `form.image_sha256` (so the two paths can't silently conflict);
  typing into the URL field clears `form.image`.
- No change to the non-advanced "Deploy VM" one-click button — it keeps
  sending `{}`, so it always gets the server's per-arch default.

## 6. Out of scope

- Fetching/caching/mirroring catalog images ourselves — `host.rs`'s
  existing `fetch_image` (https GET + sha256 verify) is reused unchanged.
- qcow2/raw catalog entries — all 5 current entries are ISOs; `image_kind`
  handling already exists and is untouched.
- Per-VM image storage/caching across multiple VMs — unchanged from
  today's behavior.
- Any image beyond the 5 above (Debian/Fedora were researched and
  rejected: too large and/or aarch64 variant isn't true one-click media).
- Auto-detecting *guest* GPU/accel needs per image — `boot: gui` is just
  informational labeling, not a capability negotiation.

## 7. Definitions of done

- An aarch64 host running `localvm.deploy` with no `image`/`image_url`
  succeeds (where today it hard-errors), pulling `alpine-virt-aarch64`.
- An x86_64 host's no-args deploy is unchanged (`tinycore-desktop`, same
  pin as today).
- `localvm.detect`'s JSON includes a 5-entry `images` array with correct
  per-entry `arch`.
- Passing `image: "<id-for-wrong-arch>"` is a validation error, not a
  deploy-time failure.
- Passing an explicit `image_url`/`image_sha256` still bypasses the
  catalog entirely, unchanged from today.
- UI advanced panel's Image dropdown only ever lists entries matching
  `detect.arch`.

- [x] Approved by user
