//! The `localvm` app's pure core: the predefined VM spec, input
//! validation, the QEMU command line, QMP status parsing, and the
//! capability schemas. Nothing here touches the registry, the
//! filesystem, processes, or the network — every side effect lives in
//! `host.rs` and the capability shells, so this module stays trivially
//! testable.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The pinned default image: TinyCore Pure64 16.2 — a ~40 MiB live ISO
/// that boots straight to a graphical desktop (flwm + wbar) with no
/// in-guest provisioning. Versioned URL + pinned sha256; bump both
/// deliberately, never "current"/"latest".
pub const DEFAULT_IMAGE_URL: &str =
    "https://tinycorelinux.net/16.x/x86_64/release/TinyCorePure64-16.2.iso";
pub const DEFAULT_IMAGE_SHA256: &str =
    "774a47b91d1dc8a20fbd8b9b7570aaa3e770752a79f91220a6b85cc654e82ad6";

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
/// entry's version deliberately (new id, or leave the old one retired),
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

/// The predefined one-click spec. Small enough to run anywhere, big
/// enough to be useful: 2 vCPU / 2 GiB / an 8 GiB sparse qcow2 data
/// disk.
pub const DEFAULT_CPUS: u32 = 2;
pub const DEFAULT_MEMORY_MB: u32 = 2048;
pub const DEFAULT_DISK_GB: u32 = 8;

/// Input clamps — wider than the defaults but bounded so a bad input
/// can't ask QEMU for absurd resources.
pub const MAX_CPUS: u32 = 8;
pub const MIN_MEMORY_MB: u32 = 512;
pub const MAX_MEMORY_MB: u32 = 16384;
pub const MIN_DISK_GB: u32 = 2;
pub const MAX_DISK_GB: u32 = 64;

/// Download ceiling for `image_url` — generous for ISOs/disk images
/// while still bounding a hostile or broken source.
pub const MAX_IMAGE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// The `localvm.destroy` job's approval gate — the checkpoint before
/// the VM's state dir is removed.
pub const DESTROY_STEP: &str = "destroy";

/// `app_kv` scope + key prefix for VM records.
pub const KV_SCOPE: &str = "localvm";
pub const KV_PREFIX: &str = "vm.";

/// Env escape hatches for tests and unusual hosts (same pattern as the
/// dev app's `REMOTEASE_DEV_ALLOW_FILE_RELEASE_URL`): point at fake or
/// non-PATH binaries instead of probing `PATH`.
pub const QEMU_BIN_ENV: &str = "REMOTEASE_LOCALVM_QEMU_BIN";
pub const QEMU_IMG_BIN_ENV: &str = "REMOTEASE_LOCALVM_QEMU_IMG_BIN";
/// Force the accel the deploy job launches with — e.g. `tcg` on a host
/// with a `/dev/kvm` the tests must not use.
pub const ACCEL_ENV: &str = "REMOTEASE_LOCALVM_ACCEL";
/// Allow `file:` image URLs (a pre-staged local image). Off by default —
/// production downloads are https only.
pub const ALLOW_FILE_IMAGE_ENV: &str = "REMOTEASE_LOCALVM_ALLOW_FILE_IMAGE";

/// Errors the pure core reports. The capability shells map the variants
/// onto `CapabilityError` one-to-one.
#[derive(Debug)]
pub enum CoreError {
    InvalidInput(String),
    NotFound(String),
    Internal(String),
}

impl CoreError {
    pub fn invalid(msg: impl Into<String>) -> Self {
        Self::InvalidInput(msg.into())
    }
    pub fn notfound(msg: impl Into<String>) -> Self {
        Self::NotFound(msg.into())
    }
    pub fn internal(msg: impl Into<String>) -> Self {
        Self::Internal(msg.into())
    }
}

/// How the image file is attached to the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageKind {
    /// Booted read-only as a `-cdrom`; the qcow2 data disk carries any
    /// storage the guest writes (live-ISO style — the default).
    Iso,
    /// Booted as the primary virtio disk (qcow2 format).
    Qcow2,
    /// Booted as the primary virtio disk (raw format).
    Raw,
}

impl ImageKind {
    pub fn is_disk(self) -> bool {
        !matches!(self, ImageKind::Iso)
    }
}

/// Where a tracked VM came from. `Native` is RemotEase's own
/// `localvm.deploy`; `Adopted` is an existing QEMU process this host
/// found running that the user chose to start tracking — RemotEase
/// never launched it and doesn't know its image/VNC setup, so
/// capabilities that need those (`start`, `console`) refuse on this
/// origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VmOrigin {
    #[default]
    Native,
    Adopted,
}

/// Unix seconds, for `VmRecord::created_at`.
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// What a VM is made of. Every field except `name` has a predefined
/// default, which is what makes Deploy a single click.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmSpec {
    pub name: String,
    pub cpus: u32,
    pub memory_mb: u32,
    pub disk_gb: u32,
    pub image_url: String,
    /// sha256 the downloaded image must match. `None` only for a custom
    /// `image_url` whose digest the caller couldn't pin — the fetch
    /// still computes and records the actual sha256.
    pub image_sha256: Option<String>,
    pub image_kind: ImageKind,
}

/// A deployed VM: its spec plus the ports/display allocated at launch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmRecord {
    pub spec: VmSpec,
    /// VNC display index — the listener is `127.0.0.1:5900+display`,
    /// VNC-auth protected by `vnc_password`.
    pub vnc_display: u16,
    /// Loopback host port forwarded to guest :22.
    pub ssh_port: u16,
    /// The VNC-auth password set on QEMU at launch — random per VM so a
    /// local process can't drive the guest console without going through
    /// the token-authed `localvm.console`/`/ws/localvm/<name>/vnc` path.
    #[serde(default)]
    pub vnc_password: String,
    /// Unix seconds the VM was first deployed.
    pub created_at: i64,
    /// The image file's verified sha256 (what was actually fetched).
    pub image_sha256: String,
    /// `Native` unless this record came from `localvm.adopt`. Defaults
    /// to `Native` on deserialize so every record written before this
    /// field existed still loads correctly.
    #[serde(default)]
    pub origin: VmOrigin,
}

impl VmRecord {
    pub fn vnc_port(&self) -> u16 {
        5900 + self.vnc_display
    }

    pub fn kv_key(&self) -> String {
        format!("{KV_PREFIX}{}", self.spec.name)
    }
}

/// `^[a-z0-9][a-z0-9-]{0,31}$` — VM names double as directory names,
/// QMP socket paths, and `/ws/localvm/<name>` path segments.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
}

/// A fresh VNC console password — RFB VNC-auth only reads the first 8
/// bytes of a password, so exactly 8 random alphanumerics. Stored on the
/// VM record and handed out through the token-authed `localvm.console`
/// capability; QEMU's listener refuses unauthenticated sessions once
/// it's set.
pub fn gen_vnc_password() -> String {
    const ALNUM: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut bytes = [0u8; 8];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut bytes);
    bytes
        .iter()
        .map(|b| ALNUM[(*b as usize) % ALNUM.len()] as char)
        .collect()
}

/// Build a spec from `localvm.deploy`'s input, applying the predefined
/// defaults to every field the caller left out.
pub fn spec_from_input(input: &Value, arch: &str) -> Result<VmSpec, CoreError> {
    let get = |k: &str| input.get(k);

    let name = get("name")
        .and_then(Value::as_str)
        .unwrap_or("desktop")
        .to_string();
    if !valid_name(&name) {
        return Err(CoreError::invalid(format!(
            "invalid name {name:?} — expected ^[a-z0-9][a-z0-9-]{{0,31}}$"
        )));
    }

    let num = |k: &str, default: u32| -> Result<u32, CoreError> {
        match get(k) {
            None | Some(Value::Null) => Ok(default),
            Some(v) => v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| CoreError::invalid(format!("{k} must be a positive integer"))),
        }
    };

    let cpus = num("cpus", DEFAULT_CPUS)?;
    if !(1..=MAX_CPUS).contains(&cpus) {
        return Err(CoreError::invalid(format!(
            "cpus must be 1..={MAX_CPUS} (got {cpus})"
        )));
    }
    let memory_mb = num("memory_mb", DEFAULT_MEMORY_MB)?;
    if !(MIN_MEMORY_MB..=MAX_MEMORY_MB).contains(&memory_mb) {
        return Err(CoreError::invalid(format!(
            "memory_mb must be {MIN_MEMORY_MB}..={MAX_MEMORY_MB} (got {memory_mb})"
        )));
    }
    let disk_gb = num("disk_gb", DEFAULT_DISK_GB)?;
    if !(MIN_DISK_GB..=MAX_DISK_GB).contains(&disk_gb) {
        return Err(CoreError::invalid(format!(
            "disk_gb must be {MIN_DISK_GB}..={MAX_DISK_GB} (got {disk_gb})"
        )));
    }

    // Validated up front regardless of path, so a malformed
    // `image_sha256` is rejected even when it ends up unused (a catalog
    // pick's sha256 always comes from the pinned entry, never from this
    // field).
    let explicit_image_sha256 = match get("image_sha256").and_then(Value::as_str) {
        Some(s) => {
            let s = s.to_ascii_lowercase();
            if s.len() != 64 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(CoreError::invalid("image_sha256 must be 64 hex chars"));
            }
            Some(s)
        }
        None => None,
    };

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
        (url.to_string(), explicit_image_sha256)
    } else {
        // No explicit override: resolve an id from the pinned catalog —
        // either the caller's explicit pick, or this host's per-arch
        // default. Either way the result is always pinned.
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

    let image_kind = match get("image_kind").and_then(Value::as_str) {
        None | Some("iso") => ImageKind::Iso,
        Some("qcow2") => ImageKind::Qcow2,
        Some("raw") => ImageKind::Raw,
        Some(other) => {
            return Err(CoreError::invalid(format!(
                "image_kind must be iso|qcow2|raw (got {other:?})"
            )));
        }
    };

    Ok(VmSpec {
        name,
        cpus,
        memory_mb,
        disk_gb,
        image_url,
        image_sha256,
        image_kind,
    })
}

fn file_images_allowed() -> bool {
    std::env::var(ALLOW_FILE_IMAGE_ENV).is_ok_and(|v| v == "1")
}

/// The concrete paths + port allocations for one launch, bundled so
/// [`qemu_argv`] stays readable. `accel` is `"kvm"` or `"tcg"`;
/// `image_path`/`disk_path`/`vm_dir` are absolute paths the host layer
/// prepared.
pub struct LaunchPlan<'a> {
    pub qemu_bin: &'a Path,
    pub accel: &'a str,
    pub image_path: &'a Path,
    pub disk_path: &'a Path,
    pub vm_dir: &'a Path,
    pub vnc_display: u16,
    pub ssh_port: u16,
}

/// The image-cache key for a spec: the pinned sha256 when set, else the
/// sha256 of the URL. Pure, so deploy and start (and tests) agree on it.
pub fn image_key(spec: &VmSpec) -> String {
    use sha2::{Digest, Sha256};
    spec.image_sha256.clone().unwrap_or_else(|| {
        Sha256::digest(spec.image_url.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    })
}

/// The single shell command that resolves a missing QEMU on this host,
/// given `std::env::consts::OS` and a package-manager probe (`PATH`
/// lookup in production, a fixed set in tests). `None` when no known
/// command applies — the UI falls back to the existing hint text.
pub fn qemu_fix_command(os: &str, has_pkg: impl Fn(&str) -> bool) -> Option<String> {
    match os {
        "macos" => Some("brew install qemu".to_string()),
        "linux" => {
            if has_pkg("apt-get") {
                Some("sudo apt-get install -y qemu-system qemu-utils".to_string())
            } else if has_pkg("dnf") {
                Some("sudo dnf install -y qemu-kvm qemu-img".to_string())
            } else if has_pkg("pacman") {
                Some("sudo pacman -S --noconfirm qemu-full".to_string())
            } else {
                None
            }
        }
        _ => None,
    }
}

/// `q35` for x86 hosts; `virt` for `qemu-system-aarch64` (q35 is x86-only,
/// so QEMU would refuse to start). Chosen from the binary's name so the
/// argv stays a pure function of its inputs.
fn machine_type(qemu_bin: &Path) -> &'static str {
    let name = qemu_bin
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name.contains("aarch64") {
        "virt"
    } else {
        "q35"
    }
}

/// The QEMU command line for a VM. Pure function of the spec + the
/// launch plan — golden-tested so an accidental argv change is a test
/// diff, not a silent behavior change.
pub fn qemu_argv(spec: &VmSpec, plan: &LaunchPlan<'_>) -> Vec<String> {
    let s = |p: &Path| p.display().to_string();
    let mut argv: Vec<String> = vec![
        s(plan.qemu_bin),
        "-name".into(),
        format!("remotease-{}", spec.name),
        "-machine".into(),
        machine_type(plan.qemu_bin).into(),
        "-accel".into(),
        plan.accel.into(),
    ];
    argv.extend([
        "-cpu".into(),
        if plan.accel == "kvm" { "host" } else { "max" }.into(),
    ]);
    argv.extend(["-smp".into(), spec.cpus.to_string()]);
    argv.extend(["-m".into(), spec.memory_mb.to_string()]);

    match spec.image_kind {
        ImageKind::Iso => argv.extend([
            "-drive".into(),
            format!("file={},media=cdrom,readonly=on", s(plan.image_path)),
        ]),
        kind => argv.extend([
            "-drive".into(),
            format!(
                "file={},if=virtio,format={}",
                s(plan.image_path),
                if kind == ImageKind::Qcow2 {
                    "qcow2"
                } else {
                    "raw"
                }
            ),
        ]),
    }
    argv.extend([
        "-drive".into(),
        format!("file={},if=virtio,format=qcow2", s(plan.disk_path)),
    ]);

    argv.extend([
        "-netdev".into(),
        format!("user,id=net0,hostfwd=tcp:127.0.0.1:{}-:22", plan.ssh_port),
        "-device".into(),
        "virtio-net-pci,netdev=net0".into(),
        "-display".into(),
        "none".into(),
        "-vnc".into(),
        // VNC-auth via a QEMU secret object — the password file (0600, in
        // the vm dir) is written by the launch path; argv carries only its
        // path, never the password itself.
        format!("127.0.0.1:{},password-secret=vncpw", plan.vnc_display),
        "-object".into(),
        format!(
            "secret,id=vncpw,file={}",
            s(&plan.vm_dir.join("vnc.password"))
        ),
        "-qmp".into(),
        format!(
            "unix:{},server=on,wait=off",
            s(&plan.vm_dir.join("qmp.sock"))
        ),
        "-serial".into(),
        format!("file:{}", s(&plan.vm_dir.join("serial.log"))),
        "-pidfile".into(),
        s(&plan.vm_dir.join("qemu.pid")),
        "-daemonize".into(),
    ]);
    argv
}

/// Parse QMP's `query-status` reply (`{"return":{"status":"running",
/// "singlestep":false,"running":true}}`) into the plain state word.
/// `None` for anything that isn't a well-formed reply.
pub fn parse_qmp_status(line: &str) -> Option<String> {
    let v: Value = serde_json::from_str(line).ok()?;
    v.get("return")?.get("status")?.as_str().map(str::to_string)
}

/// The detected hypervisor the deploy job launches against.
#[derive(Debug, Clone)]
pub struct Hypervisor {
    pub qemu_bin: PathBuf,
    pub qemu_img_bin: PathBuf,
    /// `kvm` or `tcg`.
    pub accel: String,
}

/// `(input, output)` JSON schemas per capability.
pub mod schema {
    use serde_json::{Value, json};

    pub fn detect() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "description": "Report the host's QEMU hypervisor and the predefined VM spec (what a one-click Deploy would launch).",
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "available": { "type": "boolean" },
                    "qemu_bin": { "type": ["string", "null"] },
                    "qemu_img_bin": { "type": ["string", "null"] },
                    "accel": { "type": "string", "description": "kvm | tcg | none" },
                    "arch": { "type": "string" },
                    "defaults": { "type": "object" },
                    "hint": { "type": ["string", "null"] },
                    "fix_command": { "type": ["string", "null"], "description": "A shell command that installs QEMU, when one is known for this host." },
                    "images": {
                        "type": "array",
                        "description": "The predefined image catalog.",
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
                    }
                },
                "required": ["available", "qemu_bin", "qemu_img_bin", "accel", "arch", "defaults", "fix_command", "images"]
            }),
        )
    }

    pub fn deploy() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "description": "Deploy a GUI VM on this host as a durable job. Every field is optional — omitting all of them launches the predefined lightweight desktop.",
                "properties": {
                    "name": { "type": "string", "description": "VM name — ^[a-z0-9][a-z0-9-]{0,31}$ (default \"desktop\")" },
                    "cpus": { "type": "integer", "description": "vCPUs, 1-8 (default 2)" },
                    "memory_mb": { "type": "integer", "description": "RAM MiB, 512-16384 (default 2048)" },
                    "disk_gb": { "type": "integer", "description": "Data disk GiB, 2-64 (default 8, sparse qcow2)" },
                    "image": { "type": "string", "description": "(advanced) a predefined catalog image id — see localvm.detect's images list; ignored if image_url is also set" },
                    "image_url": { "type": "string", "description": "(advanced) https image URL — overrides the pinned catalog default" },
                    "image_sha256": { "type": "string", "description": "(advanced) sha256 the image must match — required to pin a custom image_url" },
                    "image_kind": { "type": "string", "enum": ["iso", "qcow2", "raw"], "description": "iso (live CD, default) or a bootable disk image" }
                },
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": { "job_id": { "type": "integer" } },
                "required": ["job_id"]
            }),
        )
    }

    pub fn list() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "description": "List deployed VMs with live state.",
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": { "vms": { "type": "array" } },
                "required": ["vms"]
            }),
        )
    }

    pub fn name_scoped() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "VM name" }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
            json!({ "type": "object" }),
        )
    }

    pub fn stop() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "force": { "type": "boolean", "description": "QMP quit instead of system_powerdown" }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
            json!({ "type": "object" }),
        )
    }

    pub fn destroy() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "description": "Approval-gated job: power off and permanently delete the VM and its disk.",
                "properties": {
                    "name": { "type": "string" }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": { "job_id": { "type": "integer" } },
                "required": ["job_id"]
            }),
        )
    }

    pub fn console() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string" }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "vnc_host": { "type": "string" },
                    "vnc_port": { "type": "integer" },
                    "vnc_url": { "type": "string" },
                    "vnc_password": { "type": "string" },
                    "ws_url": { "type": "string" },
                    "ssh_port": { "type": "integer" },
                    "ssh_hint": { "type": "string" },
                    "state": { "type": "string" }
                }
            }),
        )
    }
}
