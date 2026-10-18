# Local VM Arch Image Catalog Implementation Plan

**Goal:** `localvm.deploy` auto-picks a pinned image that actually boots on the host's detected arch instead of hard-erroring on aarch64, and the UI offers an arch-filtered catalog dropdown instead of a blind URL field.
**Architecture:** A static `CatalogImage` table in `core.rs` (5 entries, 2 x86_64 + ... wait: 3 x86_64 + 2 aarch64) replaces the single `DEFAULT_IMAGE_URL`/`DEFAULT_IMAGE_SHA256` constants as the source of per-arch defaults; `spec_from_input` takes an explicit `arch: &str` parameter (test-injectable, no hidden env read in the pure core) and resolves `image_url`/`image_sha256` from either an explicit override, an explicit catalog `image` id, or the per-arch default — in that precedence. `detect`/`deploy` schemas and the UI surface the catalog read-only.
**Tech stack:** Rust (`remotease-app-localvm` crate), React/TypeScript (`ui/src/pages/Vms.tsx`), Vitest, cargo test.
**Spec:** `docs/superpowers/specs/2026-10-18-localvm-arch-image-catalog-design.md`
**Global constraints:**
- Catalog is a static in-code array — no network/disk loading.
- Checksums must be the real, currently-published values (already fetched and verified for this plan — see task 1 for the exact strings).
- x86_64's existing default (`tinycore-desktop`, same URL+sha256 as today's `DEFAULT_IMAGE_URL`/`DEFAULT_IMAGE_SHA256`) must not change — every existing test that asserts against those constants keeps passing unmodified in value, only gaining the new `arch` parameter at call sites.
- `image_url` explicit override still fully bypasses the catalog (today's behavior, unchanged).

---

## Tasks

### Task 1 — catalog data + invariant test

**Files:** `crates/apps/remotease-app-localvm/src/core.rs` (add), `crates/apps/remotease-app-localvm/tests/localvm.rs` (add test)

**RED** — add to `tests/localvm.rs` (after the `qmp_status_parsing` test):

```rust
#[test]
fn catalog_entries_are_well_formed_and_cover_both_arches() {
    assert_eq!(core::CATALOG.len(), 5);
    let mut ids = std::collections::HashSet::new();
    for img in core::CATALOG {
        assert!(ids.insert(img.id), "duplicate catalog id {}", img.id);
        assert!(img.url.starts_with("https://"), "{}: url must be https", img.id);
        assert_eq!(img.sha256.len(), 64, "{}: sha256 must be 64 hex chars", img.id);
        assert!(
            img.sha256.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "{}: sha256 must be lowercase hex",
            img.id
        );
        assert!(matches!(img.arch, "x86_64" | "aarch64"), "{}: bad arch {}", img.id, img.arch);
        assert!(matches!(img.boot, "gui" | "console"), "{}: bad boot {}", img.id, img.boot);
    }
    assert_eq!(core::CATALOG.iter().filter(|i| i.arch == "x86_64").count(), 3);
    assert_eq!(core::CATALOG.iter().filter(|i| i.arch == "aarch64").count(), 2);
    let tinycore = core::catalog_image("tinycore-desktop").unwrap();
    assert_eq!(tinycore.url, core::DEFAULT_IMAGE_URL);
    assert_eq!(tinycore.sha256, core::DEFAULT_IMAGE_SHA256);
    assert_eq!(core::default_image_id_for_arch("x86_64"), "tinycore-desktop");
    assert_eq!(core::default_image_id_for_arch("aarch64"), "alpine-virt-aarch64");
    assert!(core::catalog_image("no-such-id").is_none());
}
```

**Verify RED:** `cargo test -p remotease-app-localvm catalog_entries_are_well_formed --no-run` → fails to compile (`CATALOG`, `catalog_image`, `default_image_id_for_arch` don't exist).

**GREEN** — add to `core.rs`, right after the existing `DEFAULT_IMAGE_URL`/`DEFAULT_IMAGE_SHA256` consts:

```rust
/// A pinned, boot-ready image offered by the predefined catalog.
/// Everything here is baked in at compile time — never fetched or
/// resolved from a remote index.
#[derive(Debug, Clone, Copy)]
pub struct CatalogImage {
    pub id: &'static str,
    pub arch: &'static str,
    /// Always "iso" today — every catalog entry is a live ISO.
    pub kind: &'static str,
    /// "gui" (boots to a graphical desktop) or "console".
    pub boot: &'static str,
    pub label: &'static str,
    pub size_mb: u32,
    pub url: &'static str,
    pub sha256: &'static str,
}

/// The predefined image catalog: one GUI default per arch plus
/// alternatives, each independently pinned by URL + sha256. Bump an
/// entry's version deliberately (new id or leave the old one retired),
/// never edit a shipped id's url/sha256 in place.
pub const CATALOG: &[CatalogImage] = &[
    CatalogImage {
        id: "tinycore-desktop",
        arch: "x86_64",
        kind: "iso",
        boot: "gui",
        label: "TinyCore Pure64 16.2",
        size_mb: 42,
        url: DEFAULT_IMAGE_URL,
        sha256: DEFAULT_IMAGE_SHA256,
    },
    CatalogImage {
        id: "alpine-virt-x86_64",
        arch: "x86_64",
        kind: "iso",
        boot: "console",
        label: "Alpine virt 3.24.2",
        size_mb: 55,
        url: "https://dl-cdn.alpinelinux.org/alpine/v3.24/releases/x86_64/alpine-virt-3.24.2-x86_64.iso",
        sha256: "3ab424762af704b2c2a9e57df1dc37f982af260071504d977f2fb96822e7130b",
    },
    CatalogImage {
        id: "void-xfce-x86_64",
        arch: "x86_64",
        kind: "iso",
        boot: "gui",
        label: "Void Linux live XFCE 20250202",
        size_mb: 950,
        url: "https://repo-default.voidlinux.org/live/current/void-live-x86_64-20250202-xfce.iso",
        sha256: "40ff378e6cbc74680b30eb0af0003af0abc750b2589f18d4733f9f30bcc79d5b",
    },
    CatalogImage {
        id: "alpine-virt-aarch64",
        arch: "aarch64",
        kind: "iso",
        boot: "console",
        label: "Alpine virt 3.24.2",
        size_mb: 55,
        url: "https://dl-cdn.alpinelinux.org/alpine/v3.24/releases/aarch64/alpine-virt-3.24.2-aarch64.iso",
        sha256: "a57ba668b5f6b17a670fcf8e799d5d7fe43766ed086d6ce2927b0625bf43dbf6",
    },
    CatalogImage {
        id: "void-xfce-aarch64",
        arch: "aarch64",
        kind: "iso",
        boot: "gui",
        label: "Void Linux live XFCE 20250202",
        size_mb: 950,
        url: "https://repo-default.voidlinux.org/live/current/void-live-aarch64-20250202-xfce.iso",
        sha256: "b301790f4f2ad1a21c79683ab5f63313df899576b2b40f0e6e229e104c4254fa",
    },
];

/// The catalog id a bare (no `image`/`image_url`) deploy resolves to on
/// this arch. x86_64 keeps today's TinyCore desktop; aarch64 gets the
/// smallest, fastest-booting option since TCG emulation is common there.
pub fn default_image_id_for_arch(arch: &str) -> &'static str {
    if arch == "aarch64" {
        "alpine-virt-aarch64"
    } else {
        "tinycore-desktop"
    }
}

pub fn catalog_image(id: &str) -> Option<&'static CatalogImage> {
    CATALOG.iter().find(|c| c.id == id)
}
```

**Verify GREEN:** `cargo test -p remotease-app-localvm catalog_entries_are_well_formed`
**Success:** test passes; `cargo build -p remotease-app-localvm` clean.

---

### Task 2 — thread `arch` through `spec_from_input` and resolve via the catalog

**Files:** `crates/apps/remotease-app-localvm/src/core.rs`, `crates/apps/remotease-app-localvm/tests/localvm.rs`

**RED** — update every existing `spec_from_input(&...)` call in `tests/localvm.rs` to `spec_from_input(&..., "x86_64")` (lines with the calls: `empty_input_yields_the_predefined_spec`, `spec_validation_rejects_bad_input`, `custom_https_image_may_be_unpinned`, `qemu_argv_golden_kvm_iso`, `qemu_argv_disk_image_and_tcg`, the `file:///tmp/x.iso` assertion inside `deploy_then_gated_destroy_with_stub_qemu`, `qemu_argv_uses_virt_machine_for_aarch64`, `image_key_matches_between_deploy_and_start_for_unpinned_images` — 8 call sites). Also add new tests:

```rust
#[test]
fn aarch64_host_with_no_image_gets_the_arm_default_instead_of_x86_64() {
    let spec = spec_from_input(&json!({}), "aarch64").unwrap();
    let entry = core::catalog_image("alpine-virt-aarch64").unwrap();
    assert_eq!(spec.image_url, entry.url);
    assert_eq!(spec.image_sha256.as_deref(), Some(entry.sha256));
}

#[test]
fn explicit_catalog_image_id_resolves_its_pinned_url_and_sha() {
    let spec = spec_from_input(
        &json!({ "name": "desk-2", "image": "void-xfce-x86_64" }),
        "x86_64",
    )
    .unwrap();
    let entry = core::catalog_image("void-xfce-x86_64").unwrap();
    assert_eq!(spec.image_url, entry.url);
    assert_eq!(spec.image_sha256.as_deref(), Some(entry.sha256));
}

#[test]
fn catalog_image_for_the_wrong_arch_is_rejected() {
    assert!(
        spec_from_input(&json!({ "image": "void-xfce-aarch64" }), "x86_64").is_err(),
        "an aarch64-only catalog id must fail validation on an x86_64 host"
    );
}

#[test]
fn unknown_catalog_image_id_is_rejected() {
    assert!(spec_from_input(&json!({ "image": "nope" }), "x86_64").is_err());
}

#[test]
fn explicit_image_url_still_overrides_the_catalog() {
    let spec = spec_from_input(
        &json!({ "image": "void-xfce-aarch64", "image_url": "https://example.com/custom.iso" }),
        "aarch64",
    )
    .unwrap();
    assert_eq!(spec.image_url, "https://example.com/custom.iso");
    assert_eq!(spec.image_sha256, None, "unpinned override has no catalog sha256");
}
```

**Verify RED:** `cargo test -p remotease-app-localvm --no-run` → fails to compile (signature mismatch: `spec_from_input` still takes one arg).

**GREEN** — in `core.rs`, change the signature and the image-resolution block of `spec_from_input`:

```rust
pub fn spec_from_input(input: &Value, arch: &str) -> Result<VmSpec, CoreError> {
```

Replace the existing `image_url`/`image_sha256` block (current lines ~217–241) with:

```rust
    let explicit_image_url = get("image_url").and_then(Value::as_str);
    let (image_url, image_sha256): (String, Option<String>) = if let Some(url) = explicit_image_url
    {
        let is_https = url.starts_with("https://");
        let is_file = url.starts_with("file://") || url.starts_with('/');
        if !is_https && !(is_file && file_images_allowed()) {
            return Err(CoreError::invalid(
                "image_url must be an https:// URL (file: needs REMOTEASE_LOCALVM_ALLOW_FILE_IMAGE=1)",
            ));
        }
        let sha = match get("image_sha256").and_then(Value::as_str) {
            Some(s) => {
                let s = s.to_ascii_lowercase();
                if s.len() != 64 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Err(CoreError::invalid("image_sha256 must be 64 hex chars"));
                }
                Some(s)
            }
            None => None,
        };
        (url.to_string(), sha)
    } else {
        let id = get("image")
            .and_then(Value::as_str)
            .unwrap_or_else(|| default_image_id_for_arch(arch));
        let entry = catalog_image(id)
            .ok_or_else(|| CoreError::invalid(format!("unknown image id {id:?}")))?;
        if entry.arch != arch {
            return Err(CoreError::invalid(format!(
                "image {id:?} is built for {}, this host is {arch}",
                entry.arch
            )));
        }
        (entry.url.to_string(), Some(entry.sha256.to_string()))
    };
```

(Delete the old standalone `image_sha256` match block below it — it's now folded into the branch above.)

**Verify GREEN:** `cargo test -p remotease-app-localvm`
**Success:** all tests in the crate compile and pass, including the 5 new ones and the 8 updated call sites.

---

### Task 3 — `deploy.rs`: drop the hardcoded x86_64 check, pass real arch

**Files:** `crates/apps/remotease-app-localvm/src/deploy.rs`

**RED** — this is a deletion + call-site fix with no new assertable behavior beyond task 2's tests already covering resolution; the regression this guards is "an aarch64 host's bare deploy must not hit the old hard error." Add to `tests/localvm.rs`:

```rust
#[tokio::test]
async fn bare_deploy_input_is_accepted_regardless_of_host_arch() {
    let h = harness().await;
    // spec_from_input itself (exercised through the capability's input
    // validation step) must never hard-fail here — the old deploy.rs
    // special case duplicated this check post-validation and is being
    // removed in this task.
    let err = invoke(&h, "localvm.deploy", json!({ "name": "BAD NAME" }))
        .await
        .expect_err("still rejects a genuinely bad name");
    assert_eq!(err.code(), "invalid_input");
    // A validly-named bare deploy passes the capability's input
    // validation (it may still fail later for lack of a real QEMU on
    // the test host — that's `deploy_then_gated_destroy_with_stub_qemu`'s
    // concern, not this test's).
    assert!(core::spec_from_input(&json!({}), std::env::consts::ARCH).is_ok());
}
```

**Verify RED:** passes already (this test doesn't exercise the bug directly — the real regression guard is task 2's `aarch64_host_with_no_image_gets_the_arm_default_instead_of_x86_64`). Skip a RED step here; proceed straight to GREEN since this task is a pure deletion with no new core behavior.

**GREEN** — in `deploy.rs`:
1. `DeployCapability::call`: change `core::spec_from_input(&input)` → `core::spec_from_input(&input, std::env::consts::ARCH)`.
2. `DeployJob::deploy_inner`: delete the block:
   ```rust
   // The bundled default image is an x86_64 ISO — it cannot boot under
   // qemu-system-aarch64, so say so now instead of failing at launch.
   if std::env::consts::ARCH == "aarch64" && spec.image_url == core::DEFAULT_IMAGE_URL {
       return Err(cerr(core::CoreError::invalid(
           "the default image is x86_64-only; on an aarch64 host pass an arm64 \
            qcow2 via image_url (and image_sha256)",
       )));
   }
   ```

**Verify GREEN:** `cargo test -p remotease-app-localvm`
**Success:** `deploy_then_gated_destroy_with_stub_qemu` and all other existing acceptance tests still pass; no reference to the deleted check remains (`grep -n "x86_64-only" crates/apps/remotease-app-localvm/src/*.rs` returns nothing).

---

### Task 4 — schema: `deploy` input gains `image`, `detect` output gains `images` + arch-correct `defaults`

**Files:** `crates/apps/remotease-app-localvm/src/core.rs` (schema module), `crates/apps/remotease-app-localvm/src/detect.rs`, `crates/apps/remotease-app-localvm/tests/localvm.rs`

**RED** — update `detect_reports_the_environment_and_defaults` in `tests/localvm.rs`:

```rust
#[tokio::test]
async fn detect_reports_the_environment_and_defaults() {
    let h = harness().await;
    let out = invoke(&h, "localvm.detect", json!({})).await.unwrap();
    assert!(out["available"].is_boolean());
    assert!(matches!(out["accel"].as_str(), Some("kvm" | "tcg")));
    let arch = out["arch"].as_str().unwrap().to_string();
    let d = &out["defaults"];
    assert_eq!(d["name"], "desktop");
    assert_eq!(d["cpus"], 2);
    let default_entry = core::catalog_image(core::default_image_id_for_arch(&arch)).unwrap();
    assert_eq!(d["image_url"], default_entry.url);
    assert_eq!(d["image_sha256"], default_entry.sha256);
    let images = out["images"].as_array().expect("images must be an array");
    assert_eq!(images.len(), core::CATALOG.len());
    assert!(
        images.iter().any(|i| i["id"] == default_entry.id && i["arch"] == arch),
        "the resolved default must be in the images list: {images:?}"
    );
    for img in images {
        assert!(img["id"].is_string());
        assert!(img["arch"].is_string());
        assert!(img["boot"].is_string());
        assert!(img["label"].is_string());
        assert!(img["size_mb"].is_number());
    }
    assert!(
        out.as_object().unwrap().contains_key("fix_command"),
        "fix_command must always be present (null or a string): {out}"
    );
    if out["qemu_bin"].is_null() {
        assert!(out["hint"].as_str().unwrap().contains("install"));
        assert!(
            out["fix_command"].is_null() || out["fix_command"].as_str().unwrap().contains("install"),
            "fix_command must be absent or an install command: {out}"
        );
    } else {
        assert!(
            out["fix_command"].is_null(),
            "fix_command must be null once QEMU is already found"
        );
    }
}
```

**Verify RED:** `cargo test -p remotease-app-localvm detect_reports_the_environment_and_defaults` → fails (`out["images"]` is null → `as_array()` panics).

**GREEN:**

In `core.rs::schema::detect()`, add to the output `properties`:
```rust
"images": {
    "type": "array",
    "items": {
        "type": "object",
        "properties": {
            "id": { "type": "string" },
            "arch": { "type": "string" },
            "kind": { "type": "string" },
            "boot": { "type": "string", "description": "gui | console" },
            "label": { "type": "string" },
            "size_mb": { "type": "integer" }
        }
    }
},
```
and add `"images"` to the `"required"` array.

In `core.rs::schema::deploy()`, add to the input `properties` (near `image_url`):
```rust
"image": { "type": "string", "description": "(advanced) a predefined catalog image id — see localvm.detect's images list; ignored if image_url is also set" },
```

In `detect.rs::DetectCapability::call`, replace the `"defaults"` block's `image_url`/`image_sha256` and add `"images"`:

```rust
let default_entry =
    core::catalog_image(core::default_image_id_for_arch(&d.arch)).expect("default id is always valid");
let images: Vec<Value> = core::CATALOG
    .iter()
    .map(|img| {
        json!({
            "id": img.id,
            "arch": img.arch,
            "kind": img.kind,
            "boot": img.boot,
            "label": img.label,
            "size_mb": img.size_mb,
        })
    })
    .collect();
Ok(json!({
    "available": available,
    "qemu_bin": d.qemu_bin.map(|p| p.display().to_string()),
    "qemu_img_bin": d.qemu_img_bin.map(|p| p.display().to_string()),
    "accel": d.accel,
    "arch": d.arch,
    "fix_command": d.fix_command,
    "defaults": {
        "name": "desktop",
        "cpus": core::DEFAULT_CPUS,
        "memory_mb": core::DEFAULT_MEMORY_MB,
        "disk_gb": core::DEFAULT_DISK_GB,
        "image_url": default_entry.url,
        "image_sha256": default_entry.sha256,
        "image_kind": "iso",
    },
    "images": images,
    "hint": hint,
}))
```

**Verify GREEN:** `cargo test -p remotease-app-localvm`
**Success:** updated test passes; full crate test suite green.

---

### Task 5 — full crate regression pass

**Files:** none (verification only)

**Verify:** `cargo test -p remotease-app-localvm` and `cargo build -p remotease-app-localvm`
**Success:** 0 failures. `grep -rn "DEFAULT_IMAGE_URL\|DEFAULT_IMAGE_SHA256" crates/apps/remotease-app-localvm/src/` shows they're now only referenced from inside the `tinycore-desktop` `CatalogImage` literal and doc comments (confirms nothing else still special-cases the old single default).

---

### Task 6 — UI types: `api.ts` gains `LocalVmImage`, `images`, `image`

**Files:** `ui/src/api.ts`

**RED** — add to `ui/src/pages/Vms.test.tsx`'s `DETECT` fixture (used by nearly every test in the file) an `images` array so the component (once it reads `detect.images`) has real data to filter — this is prep for task 7's RED, not independently assertable yet. Skip a standalone RED for a pure type addition; type-check is the verification:

**GREEN** — in `api.ts`, add near the existing `LocalVmDetect`/`LocalVmDeployInput` interfaces (around line 354–410):

```ts
export interface LocalVmImage {
  id: string
  arch: string
  kind: string
  boot: 'gui' | 'console'
  label: string
  size_mb: number
}
```

Add `images: LocalVmImage[]` to `LocalVmDetect`, and `image?: string` to `LocalVmDeployInput`.

**Verify GREEN:** `cd ui && npx tsc --noEmit`
**Success:** no type errors.

---

### Task 7 — UI: arch-filtered image dropdown in the advanced panel

**Files:** `ui/src/pages/Vms.tsx`, `ui/src/pages/Vms.test.tsx`

**RED** — in `Vms.test.tsx`, update the shared `DETECT` fixture to include:

```ts
images: [
  { id: 'tinycore-desktop', arch: 'x86_64', kind: 'iso', boot: 'gui', label: 'TinyCore Pure64 16.2', size_mb: 42 },
  { id: 'alpine-virt-x86_64', arch: 'x86_64', kind: 'iso', boot: 'console', label: 'Alpine virt 3.24.2', size_mb: 55 },
  { id: 'void-xfce-x86_64', arch: 'x86_64', kind: 'iso', boot: 'gui', label: 'Void Linux live XFCE 20250202', size_mb: 950 },
  { id: 'alpine-virt-aarch64', arch: 'aarch64', kind: 'iso', boot: 'console', label: 'Alpine virt 3.24.2', size_mb: 55 },
  { id: 'void-xfce-aarch64', arch: 'aarch64', kind: 'iso', boot: 'gui', label: 'Void Linux live XFCE 20250202', size_mb: 950 },
],
```

and add a new test:

```tsx
it('advanced panel only offers images matching the detected host arch', async () => {
  mockLocalvm()
  render(<Vms />)
  await userEvent.click(await screen.findByRole('button', { name: 'Advanced' }))
  const select = await screen.findByRole('combobox', { name: 'Image' })
  const options = within(select).getAllByRole('option')
  const values = options.map((o) => o.textContent)
  expect(values.some((v) => v?.includes('TinyCore'))).toBe(true)
  expect(values.some((v) => v?.includes('Void'))).toBe(true)
  expect(values.some((v) => v?.includes('alpine-virt-aarch64'))).toBe(false)
  // picking a catalog image sets form.image and clears any typed URL
  await userEvent.selectOptions(select, 'void-xfce-x86_64')
  await userEvent.click(screen.getByRole('button', { name: 'Deploy with these settings' }))
  const call = (globalThis.fetch as ReturnType<typeof vi.fn>).mock.calls.find(
    ([u]) => (typeof u === 'string' ? u : u.toString()).includes('localvm.deploy'),
  )
  const body = JSON.parse((call?.[1] as RequestInit).body as string)
  expect(body.image).toBe('void-xfce-x86_64')
  expect(body.image_url).toBeUndefined()
})
```

(add `within` to the existing `@testing-library/react` import.)

**Verify RED:** `cd ui && npx vitest run src/pages/Vms.test.tsx` → fails (`getByRole('combobox', { name: 'Image' })` not found).

**GREEN** — in `Vms.tsx`, add a `<select>` above the existing "Image URL (https)" `<Input>` inside the `showAdvanced` block:

```tsx
<label className="field">
  <span className="field-label">Image</span>
  <select
    aria-label="Image"
    value={form.image ?? ''}
    onChange={(e) => {
      const id = e.target.value
      setForm((f) => ({ ...f, image: id || undefined, image_url: undefined, image_sha256: undefined }))
    }}
  >
    <option value="">Default for this host</option>
    {(detect?.images ?? [])
      .filter((img) => img.arch === detect?.arch)
      .map((img) => (
        <option key={img.id} value={img.id}>
          {img.label} ({img.boot}, {img.size_mb} MB)
        </option>
      ))}
  </select>
</label>
```

and change the existing Image URL input's `onChange` to also clear `form.image`:

```tsx
onChange={(e) =>
  setForm((f) => ({ ...f, image_url: e.target.value, image: undefined }))
}
```

**Verify GREEN:** `cd ui && npx vitest run src/pages/Vms.test.tsx`
**Success:** new test passes; every previously-passing test in the file still passes (run the whole file, not just the new test).

---

### Task 8 — full regression pass (backend + frontend)

**Files:** none (verification only)

**Verify:**
```
cargo test -p remotease-app-localvm
cd ui && npx tsc --noEmit && npx vitest run src/pages/Vms.test.tsx
```
**Success:** all green. Manually sanity-check in the app (per the `verify` skill) is out of scope for this plan since the catalog images are large real downloads — not fetched in this task, only referenced by URL/sha for a future real deploy.

- [x] Approved by user
