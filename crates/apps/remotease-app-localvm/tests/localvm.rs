//! `localvm` acceptance:
//!
//! - `spec_from_input` applies the predefined one-click spec, clamps the
//!   ranges, and enforces https-only images + pinned sha256.
//! - `qemu_argv` is golden — the exact QEMU command line a deploy emits.
//! - Through the registry: `localvm.detect` reports the environment,
//!   `localvm.list`/`status`/`console`/`destroy` behave on unknown
//!   names, and a full `localvm.deploy` → `localvm.destroy` cycle runs
//!   against fake `qemu`/`qemu-img` binaries (the
//!   `REMOTEASE_LOCALVM_*` env seam), with the destroy job parked at its
//!   `destroy` approval gate.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use remotease_app_localvm::core::{self, ImageKind, spec_from_input};
use remotease_app_localvm::register;
use remotease_inventory::Inventory;
use remotease_jobs::{JobId, JobState, Jobs};
use remotease_registry::{Actor, CapabilityError, Registry};
use remotease_secrets::SecretStore;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

// ---------- pure core ----------

#[test]
fn empty_input_yields_the_predefined_spec() {
    let spec = spec_from_input(&json!({}), "x86_64").unwrap();
    assert_eq!(spec.name, "desktop");
    assert_eq!(spec.cpus, core::DEFAULT_CPUS);
    assert_eq!(spec.memory_mb, core::DEFAULT_MEMORY_MB);
    assert_eq!(spec.disk_gb, core::DEFAULT_DISK_GB);
    assert_eq!(spec.image_url, core::DEFAULT_IMAGE_URL);
    assert_eq!(
        spec.image_sha256.as_deref(),
        Some(core::DEFAULT_IMAGE_SHA256),
        "the default image must always be pinned"
    );
    assert_eq!(spec.image_kind, ImageKind::Iso);
}

#[test]
fn spec_validation_rejects_bad_input() {
    let cases = [
        json!({ "name": "Bad_Name" }),
        json!({ "name": "-lead" }),
        json!({ "name": "x".repeat(33) }),
        json!({ "cpus": 0 }),
        json!({ "cpus": 9 }),
        json!({ "memory_mb": 256 }),
        json!({ "disk_gb": 1 }),
        json!({ "disk_gb": 65 }),
        json!({ "image_url": "http://example.com/x.iso" }),
        json!({ "image_sha256": "nothex" }),
        json!({ "image_kind": "vhd" }),
    ];
    for input in cases {
        assert!(
            spec_from_input(&input, "x86_64").is_err(),
            "input must be rejected: {input}"
        );
    }
}

#[test]
fn custom_https_image_may_be_unpinned() {
    let spec = spec_from_input(
        &json!({
            "name": "lab-1",
            "image_url": "https://example.com/custom.iso",
        }),
        "x86_64",
    )
    .unwrap();
    assert_eq!(spec.name, "lab-1");
    assert_eq!(spec.image_sha256, None);
}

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
    assert_eq!(
        spec.image_sha256, None,
        "unpinned override has no catalog sha256"
    );
}

#[test]
fn qemu_fix_command_covers_known_package_managers() {
    assert_eq!(
        core::qemu_fix_command("macos", |_| false),
        Some("brew install qemu".to_string())
    );
    assert_eq!(
        core::qemu_fix_command("linux", |pm| pm == "apt-get"),
        Some("sudo apt-get install -y qemu-system qemu-utils".to_string())
    );
    assert_eq!(
        core::qemu_fix_command("linux", |pm| pm == "dnf"),
        Some("sudo dnf install -y qemu-kvm qemu-img".to_string())
    );
    assert_eq!(
        core::qemu_fix_command("linux", |pm| pm == "pacman"),
        Some("sudo pacman -S --noconfirm qemu-full".to_string())
    );
    // Linux with no recognized package manager, or an unhandled OS
    // (Windows): no single command applies — the UI falls back to the
    // existing hint text.
    assert_eq!(core::qemu_fix_command("linux", |_| false), None);
    assert_eq!(core::qemu_fix_command("windows", |_| false), None);
}

#[test]
fn qemu_argv_golden_kvm_iso() {
    let spec = spec_from_input(&json!({ "name": "desk-1" }), "x86_64").unwrap();
    let argv = core::qemu_argv(
        &spec,
        &core::LaunchPlan {
            qemu_bin: PathBuf::from("/usr/bin/qemu-system-x86_64").as_path(),
            accel: "kvm",
            image_path: PathBuf::from("/data/localvm/images/abc").as_path(),
            disk_path: PathBuf::from("/data/localvm/vms/desk-1/data.qcow2").as_path(),
            vm_dir: PathBuf::from("/data/localvm/vms/desk-1").as_path(),
            vnc_display: 2,
            ssh_port: 45678,
        },
    );
    assert_eq!(
        argv,
        vec![
            "/usr/bin/qemu-system-x86_64",
            "-name",
            "remotease-desk-1",
            "-machine",
            "q35",
            "-accel",
            "kvm",
            "-cpu",
            "host",
            "-smp",
            "2",
            "-m",
            "2048",
            "-drive",
            "file=/data/localvm/images/abc,media=cdrom,readonly=on",
            "-drive",
            "file=/data/localvm/vms/desk-1/data.qcow2,if=virtio,format=qcow2",
            "-netdev",
            "user,id=net0,hostfwd=tcp:127.0.0.1:45678-:22",
            "-device",
            "virtio-net-pci,netdev=net0",
            "-display",
            "none",
            "-vnc",
            "127.0.0.1:2,password-secret=vncpw",
            "-object",
            "secret,id=vncpw,file=/data/localvm/vms/desk-1/vnc.password",
            "-qmp",
            "unix:/data/localvm/vms/desk-1/qmp.sock,server=on,wait=off",
            "-serial",
            "file:/data/localvm/vms/desk-1/serial.log",
            "-pidfile",
            "/data/localvm/vms/desk-1/qemu.pid",
            "-daemonize",
        ]
    );
}

#[test]
fn qemu_argv_disk_image_and_tcg() {
    let spec = spec_from_input(
        &json!({
            "name": "raw-1",
            "image_url": "https://example.com/d.qcow2",
            "image_kind": "qcow2",
        }),
        "x86_64",
    )
    .unwrap();
    let argv = core::qemu_argv(
        &spec,
        &core::LaunchPlan {
            qemu_bin: PathBuf::from("/q").as_path(),
            accel: "tcg",
            image_path: PathBuf::from("/img").as_path(),
            disk_path: PathBuf::from("/disk").as_path(),
            vm_dir: PathBuf::from("/vm").as_path(),
            vnc_display: 0,
            ssh_port: 1,
        },
    );
    // TCG can't use `host` cpu; the bootable image attaches as virtio.
    assert!(argv.windows(2).any(|w| w == ["-cpu", "max"]));
    assert!(argv.iter().any(|a| a == "file=/img,if=virtio,format=qcow2"));
}

#[test]
fn catalog_entries_are_well_formed_and_cover_both_arches() {
    assert_eq!(core::CATALOG.len(), 5);
    let mut ids = std::collections::HashSet::new();
    for img in core::CATALOG {
        assert!(ids.insert(img.id), "duplicate catalog id {}", img.id);
        assert!(
            img.url.starts_with("https://"),
            "{}: url must be https",
            img.id
        );
        assert_eq!(
            img.sha256.len(),
            64,
            "{}: sha256 must be 64 hex chars",
            img.id
        );
        assert!(
            img.sha256
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "{}: sha256 must be lowercase hex",
            img.id
        );
        assert!(
            matches!(img.arch, "x86_64" | "aarch64"),
            "{}: bad arch {}",
            img.id,
            img.arch
        );
        assert!(
            matches!(img.boot, "gui" | "console"),
            "{}: bad boot {}",
            img.id,
            img.boot
        );
    }
    assert_eq!(
        core::CATALOG.iter().filter(|i| i.arch == "x86_64").count(),
        3
    );
    assert_eq!(
        core::CATALOG.iter().filter(|i| i.arch == "aarch64").count(),
        2
    );
    let tinycore = core::catalog_image("tinycore-desktop").unwrap();
    assert_eq!(tinycore.url, core::DEFAULT_IMAGE_URL);
    assert_eq!(tinycore.sha256, core::DEFAULT_IMAGE_SHA256);
    assert_eq!(
        core::default_image_id_for_arch("x86_64"),
        "tinycore-desktop"
    );
    assert_eq!(
        core::default_image_id_for_arch("aarch64"),
        "alpine-virt-aarch64"
    );
    assert!(core::catalog_image("no-such-id").is_none());
}

#[test]
fn qmp_status_parsing() {
    assert_eq!(
        core::parse_qmp_status(r#"{"return":{"status":"running","running":true}}"#).as_deref(),
        Some("running")
    );
    assert!(core::parse_qmp_status("not json").is_none());
    assert!(core::parse_qmp_status(r#"{"return":{}}"#).is_none());
}

#[test]
fn a_pre_existing_record_without_origin_deserializes_as_native() {
    // The exact JSON shape every VmRecord had before this change.
    let old = json!({
        "spec": {
            "name": "desktop", "cpus": 2, "memory_mb": 2048, "disk_gb": 8,
            "image_url": "https://example.com/x.iso",
            "image_sha256": null, "image_kind": "iso"
        },
        "vnc_display": 0, "ssh_port": 2222, "vnc_password": "",
        "created_at": 0, "image_sha256": "abc"
    });
    let rec: core::VmRecord = serde_json::from_value(old).unwrap();
    assert_eq!(rec.origin, core::VmOrigin::Native);
}

// ---------- through the registry ----------

struct Harness {
    _dir: TempDir,
    jobs: Jobs,
    registry: Registry,
    data_dir: PathBuf,
}

async fn harness() -> Harness {
    let dir = tempdir().unwrap();
    let inventory = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    let secrets = Arc::new(
        SecretStore::open(
            &dir.path().join("secrets"),
            &SecretString::from("pw".to_owned()),
        )
        .unwrap(),
    );
    let jobs = Jobs::new(
        inventory.clone(),
        secrets.clone(),
        dir.path().join("job-logs"),
    );
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(jobs.detached()));
    jobs.attach_registry(registry.clone());
    let data_dir = dir.path().join("data");
    register(&registry, data_dir.clone());
    Harness {
        _dir: dir,
        jobs,
        registry,
        data_dir,
    }
}

async fn invoke(h: &Harness, name: &str, input: Value) -> Result<Value, CapabilityError> {
    h.registry.invoke(Actor::Human, name, input).await
}

async fn wait_for(jobs: &Jobs, id: JobId, pred: impl Fn(&JobState) -> bool) -> JobState {
    for _ in 0..3000 {
        let rec = jobs.get(id).await.unwrap();
        if pred(&rec.state) {
            return rec.state;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("job {} did not reach expected state", id.0);
}

fn done(state: &JobState) -> bool {
    matches!(state, JobState::Done | JobState::Failed { .. })
}

/// A fake `qemu-system-x86_64` the test spawns directly — never through
/// `localvm.deploy`, so `Host` has no record of it. Mirrors
/// `deploy_then_gated_destroy_with_stub_qemu`'s stub style but as a
/// plain long-running process (no pidfile dance needed for discovery).
fn spawn_fake_qemu(bin_dir: &std::path::Path, args: &[&str]) -> tokio::process::Child {
    std::fs::create_dir_all(bin_dir).unwrap();
    let fake = bin_dir.join("qemu-system-x86_64");
    if !fake.exists() {
        std::fs::write(&fake, "#!/bin/sh\nsleep 60\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    tokio::process::Command::new(&fake)
        .args(args)
        .spawn()
        .unwrap()
}

#[tokio::test]
async fn discover_lists_an_untracked_qemu_process_but_not_a_tracked_one() {
    let h = harness().await;
    let mut child = spawn_fake_qemu(&h.data_dir.join("bin"), &["-m", "512"]);
    // Give it a moment to actually be running and visible to a scan.
    tokio::time::sleep(Duration::from_millis(150)).await;

    let out = invoke(&h, "localvm.discover", json!({})).await.unwrap();
    let found = out["unmanaged"].as_array().unwrap();
    assert!(
        found.iter().any(|v| v["pid"] == child.id().unwrap()),
        "expected pid {:?} in {found:?}",
        child.id()
    );

    let _ = child.kill().await;
}

#[tokio::test]
async fn start_and_console_refuse_an_adopted_record() {
    let h = harness().await;
    let mut child = spawn_fake_qemu(&h.data_dir.join("bin"), &[]);
    tokio::time::sleep(Duration::from_millis(150)).await;
    let pid = child.id().unwrap();
    invoke(
        &h,
        "localvm.adopt",
        json!({ "pid": pid, "name": "adopted-1" }),
    )
    .await
    .unwrap();

    let err = invoke(&h, "localvm.console", json!({ "name": "adopted-1" }))
        .await
        .expect_err("console must refuse an adopted record");
    assert_eq!(err.code(), "invalid_input", "{err}");

    let err = invoke(&h, "localvm.start", json!({ "name": "adopted-1" }))
        .await
        .expect_err("start must refuse an adopted record");
    assert_eq!(err.code(), "invalid_input", "{err}");

    let _ = child.kill().await;
}

#[tokio::test]
async fn cleanup_refuses_a_running_vm_and_deletes_a_stopped_one() {
    let h = harness().await;
    let mut child = spawn_fake_qemu(&h.data_dir.join("bin"), &[]);
    tokio::time::sleep(Duration::from_millis(150)).await;
    let pid = child.id().unwrap();
    invoke(
        &h,
        "localvm.adopt",
        json!({ "pid": pid, "name": "to-clean" }),
    )
    .await
    .unwrap();

    let _ = child.kill().await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let out = invoke(&h, "localvm.cleanup", json!({ "name": "to-clean" }))
        .await
        .unwrap();
    assert_eq!(out["name"], "to-clean");

    let list = invoke(&h, "localvm.list", json!({})).await.unwrap();
    assert!(
        !list["vms"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["name"] == "to-clean"),
        "cleaned-up record must be gone from the list"
    );

    let err = invoke(&h, "localvm.cleanup", json!({ "name": "to-clean" }))
        .await
        .expect_err("cleanup of an already-gone record must fail");
    assert_eq!(err.code(), "not_found", "{err}");
}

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
        images
            .iter()
            .any(|i| i["id"] == default_entry.id && i["arch"] == arch),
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
            out["fix_command"].is_null()
                || out["fix_command"].as_str().unwrap().contains("install"),
            "fix_command must be absent or an install command: {out}"
        );
    } else {
        assert!(
            out["fix_command"].is_null(),
            "fix_command must be null once QEMU is already found"
        );
    }
}

#[tokio::test]
async fn bare_deploy_input_is_accepted_regardless_of_host_arch() {
    let h = harness().await;
    let err = invoke(&h, "localvm.deploy", json!({ "name": "BAD NAME" }))
        .await
        .expect_err("still rejects a genuinely bad name");
    assert_eq!(err.code(), "invalid_input");
    // A validly-named bare deploy passes the capability's input
    // validation on any arch — the old deploy.rs special case that
    // hard-failed a bare aarch64 deploy against the x86_64 default is
    // gone; resolution now always lands on an arch-correct catalog
    // entry.
    assert!(core::spec_from_input(&json!({}), std::env::consts::ARCH).is_ok());
    assert!(core::spec_from_input(&json!({}), "aarch64").is_ok());
    assert!(core::spec_from_input(&json!({}), "x86_64").is_ok());
}

#[tokio::test]
async fn empty_list_and_unknown_vm_errors() {
    let h = harness().await;
    let out = invoke(&h, "localvm.list", json!({})).await.unwrap();
    assert_eq!(out["vms"], json!([]));

    for cap in ["localvm.status", "localvm.console", "localvm.destroy"] {
        let err = invoke(&h, cap, json!({ "name": "ghost" }))
            .await
            .expect_err("unknown VM must fail");
        assert_eq!(err.code(), "not_found", "{cap}: {err}");
    }
    // stop validates the name itself, then the record.
    let err = invoke(&h, "localvm.stop", json!({ "name": "ghost" }))
        .await
        .expect_err("unknown VM must fail");
    assert_eq!(err.code(), "not_found", "{err}");
    // bad names are invalid_input, not not_found.
    let err = invoke(&h, "localvm.status", json!({ "name": "UPPER" }))
        .await
        .expect_err("bad name must fail");
    assert_eq!(err.code(), "invalid_input", "{err}");
}

#[tokio::test]
async fn deploy_rejects_invalid_input_before_any_job() {
    let h = harness().await;
    let err = invoke(&h, "localvm.deploy", json!({ "name": "BAD" }))
        .await
        .expect_err("invalid spec must fail");
    assert_eq!(err.code(), "invalid_input", "{err}");
    assert!(
        h.jobs.list().await.unwrap().is_empty(),
        "a rejected deploy must not submit a job"
    );
}

/// Full lifecycle against stub hypervisor binaries: a fake `qemu` that
/// daemonizes by writing a pidfile and parking a `sleep`, and a fake
/// `qemu-img` that touches the disk path. Deploy records the VM;
/// destroy parks at the `destroy` gate, then deletes everything.
#[tokio::test]
async fn deploy_then_gated_destroy_with_stub_qemu() {
    let h = harness().await;

    // Stub binaries under the test dir, wired through the env seam.
    let bin = h.data_dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    // Named like the real binary (not just "qemu") so the discovery scan's
    // qemu-system-* match is exercised against a VM this host deployed
    // itself, below.
    let qemu = bin.join("qemu-system-x86_64");
    std::fs::File::create(&qemu)
        .unwrap()
        .write_all(
            // Like real QEMU, the daemon's command line names the pidfile
            // inside the VM dir: Host only signals a pid whose command line
            // names the VM, so a recycled pid is never killed. The parked
            // `sleep` must not inherit the piped stderr either —
            // `Command::output()` waits for EOF and would hang on it.
            br#"#!/bin/sh
prev=""
for a in "$@"; do
  if [ "$prev" = "-pidfile" ]; then
    sh -c 'sleep 600 & p=$!; trap "kill $p" TERM; wait $p' "$a" >/dev/null 2>&1 &
    echo $! > "$a"
  fi
  prev="$a"
done
exit 0
"#,
        )
        .unwrap();
    let qemu_img = bin.join("qemu-img");
    std::fs::File::create(&qemu_img)
        .unwrap()
        .write_all(b"#!/bin/sh\ntouch \"$4\"\nexit 0\n")
        .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&qemu, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&qemu_img, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // A 1 KiB fake image, fetched via the file: seam.
    let image = h.data_dir.join("tiny.iso");
    std::fs::write(&image, vec![0u8; 1024]).unwrap();

    // file: images are only accepted behind the env seam. Checked here,
    // before the seam is set, because env vars are process-global — in the
    // parallel validation test this raced with the set_var below.
    assert!(
        spec_from_input(&json!({ "image_url": "file:///tmp/x.iso" }), "x86_64").is_err(),
        "file: image must be rejected without the env seam"
    );

    // SAFETY-adjacent env mutation is process-global: every test that
    // touches these vars lives in this one test.
    unsafe {
        std::env::set_var(core::QEMU_BIN_ENV, &qemu);
        std::env::set_var(core::QEMU_IMG_BIN_ENV, &qemu_img);
        std::env::set_var(core::ACCEL_ENV, "tcg");
        std::env::set_var(core::ALLOW_FILE_IMAGE_ENV, "1");
    }

    // Deploy — the job detects the stub hypervisor, copies the image,
    // makes the disk, launches the stub, records.
    let out = invoke(
        &h,
        "localvm.deploy",
        json!({ "name": "lab", "image_url": image.display().to_string() }),
    )
    .await
    .unwrap();
    let job_id = JobId(out["job_id"].as_i64().unwrap());
    let state = wait_for(&h.jobs, job_id, done).await;
    assert!(
        matches!(state, JobState::Done),
        "deploy must succeed against the stub: {state:?}"
    );

    // The record exists and list reports the VM.
    let list = invoke(&h, "localvm.list", json!({})).await.unwrap();
    let vms = list["vms"].as_array().unwrap();
    assert_eq!(vms.len(), 1);
    let vm = &vms[0];
    assert_eq!(vm["name"], "lab");
    assert_eq!(vm["cpus"], 2);
    assert_eq!(vm["memory_mb"], 2048);
    assert!(vm["vnc_port"].as_u64().unwrap() >= 5900);
    assert!(vm["ssh_port"].as_u64().unwrap() > 1024);
    // The stub process parks a sleep, so the VM is not "stopped".
    assert_eq!(vm["state"], "unknown");

    // Console endpoints come back for the UI.
    let console = invoke(&h, "localvm.console", json!({ "name": "lab" }))
        .await
        .unwrap();
    assert_eq!(console["vnc_host"], "127.0.0.1");
    assert_eq!(console["ws_url"], "/ws/localvm/lab/vnc");
    assert_eq!(console["vnc_password"].as_str().unwrap().len(), 8);
    assert!(console["ssh_hint"].as_str().unwrap().contains("ssh -p"));

    // Remember the stub's parked sleep so the test can reap it.
    let stub_pid: Option<u32> =
        std::fs::read_to_string(h.data_dir.join("localvm/vms/lab/qemu.pid"))
            .ok()
            .and_then(|s| s.trim().parse().ok());

    // The deployed VM's own qemu-system-x86_64 process must not show up
    // as unmanaged — discovery excludes anything a known VmRecord's
    // pidfile already points at.
    let discovered = invoke(&h, "localvm.discover", json!({})).await.unwrap();
    let unmanaged = discovered["unmanaged"].as_array().unwrap();
    assert!(
        !unmanaged
            .iter()
            .any(|v| v["pid"].as_u64() == stub_pid.map(u64::from)),
        "the deployed VM's own qemu process must not show up as unmanaged: {unmanaged:?}"
    );

    // A second deploy of the same name fails fast, no job submitted.
    let err = invoke(
        &h,
        "localvm.deploy",
        json!({ "name": "lab", "image_url": image.display().to_string() }),
    )
    .await
    .expect_err("name collision must fail");
    assert_eq!(err.code(), "invalid_input", "{err}");

    // Destroy submits an approval-gated job that parks at "destroy".
    let out = invoke(&h, "localvm.destroy", json!({ "name": "lab" }))
        .await
        .unwrap();
    let job_id = JobId(out["job_id"].as_i64().unwrap());
    let state = wait_for(&h.jobs, job_id, |s| {
        matches!(
            s,
            JobState::AwaitingApproval { .. } | JobState::Failed { .. }
        )
    })
    .await;
    assert!(
        matches!(state, JobState::AwaitingApproval { ref step } if step == "destroy"),
        "destroy must park at the destroy gate: {state:?}"
    );
    // The record is still there until approval.
    assert_eq!(
        invoke(&h, "localvm.list", json!({})).await.unwrap()["vms"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    h.jobs.approve(job_id).await.unwrap();
    let state = wait_for(&h.jobs, job_id, done).await;
    assert!(
        matches!(state, JobState::Done),
        "approved destroy must finish: {state:?}"
    );

    // Everything is gone: no record, no state dir.
    let list = invoke(&h, "localvm.list", json!({})).await.unwrap();
    assert_eq!(list["vms"], json!([]));
    assert!(!h.data_dir.join("localvm/vms/lab").exists());

    // Reap the stub's parked sleep before the tempdir drops.
    if let Some(pid) = stub_pid {
        let _ = std::process::Command::new("kill")
            .arg(pid.to_string())
            .output();
    }
}

#[test]
fn qemu_argv_uses_virt_machine_for_aarch64() {
    let spec = spec_from_input(&json!({ "name": "arm-1" }), "x86_64").unwrap();
    let plan = |bin: &'static str| core::LaunchPlan {
        qemu_bin: std::path::Path::new(bin),
        accel: "kvm",
        image_path: std::path::Path::new("/i"),
        disk_path: std::path::Path::new("/d"),
        vm_dir: std::path::Path::new("/v"),
        vnc_display: 1,
        ssh_port: 2222,
    };
    let machine = |argv: Vec<String>| {
        let i = argv.iter().position(|a| a == "-machine").unwrap();
        argv[i + 1].clone()
    };
    assert_eq!(
        machine(core::qemu_argv(
            &spec,
            &plan("/usr/bin/qemu-system-aarch64")
        )),
        "virt"
    );
    assert_eq!(
        machine(core::qemu_argv(&spec, &plan("/usr/bin/qemu-system-x86_64"))),
        "q35"
    );
}

#[test]
fn image_key_matches_between_deploy_and_start_for_unpinned_images() {
    // Unpinned custom image: the key is derived from the URL, not from the
    // fetched content digest the record stores — start must use this key.
    let unpinned = spec_from_input(
        &json!({
            "name": "lab-1",
            "image_url": "https://example.com/custom.iso",
        }),
        "x86_64",
    )
    .unwrap();
    let key = core::image_key(&unpinned);
    assert_eq!(key.len(), 64);
    assert_ne!(Some(&key), unpinned.image_sha256.as_ref());

    let pinned = spec_from_input(&json!({ "name": "lab-2" }), "x86_64").unwrap();
    assert_eq!(Some(core::image_key(&pinned)), pinned.image_sha256);
}
