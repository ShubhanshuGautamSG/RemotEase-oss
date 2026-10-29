//! M10 Task 2: `plugin.index` / `plugin.install` / `plugin.update` /
//! `plugin.outdated` — the signed-catalog distribution surface.
//!
//! Every fetch is an injected seam ([`IndexFetch`]/[`WasmFetch`]
//! fixtures) and every signature uses a generated fixture keypair —
//! no network anywhere in this file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ed25519_dalek::{Signer, SigningKey};
use remotease_inventory::Inventory;
use remotease_platform_caps::plugin_admin::PluginAdminEntry;
use remotease_platform_caps::plugin_index::{PluginIndexEntry, index_sig_message};
use remotease_platform_caps::plugin_registry::{
    HttpsIndexFetch, HttpsWasmFetch, IndexFetch, PluginIndexCapability, PluginIndexClient,
    PluginInstallCapability, PluginOutdatedCapability, PluginRegistryBackend,
    PluginUpdateCapability, WasmFetch,
};
use remotease_registry::{
    Actor, CallCtx, Capability, CapabilityError, JobHandler, JobMeta, JobRun, JobsHandle, Registry,
    StepStatus,
};
use remotease_secrets::SecretStore;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

const SEED: [u8; 32] = [7u8; 32];

fn fixture_key() -> SigningKey {
    SigningKey::from_bytes(&SEED)
}

/// One valid catalog entry — tests clone and edit fields.
fn entry(id: &str, version: &str) -> PluginIndexEntry {
    PluginIndexEntry {
        id: id.to_string(),
        name: "Fixture Plugin".to_string(),
        version: version.to_string(),
        publisher: "remotease".to_string(),
        wasm_url: format!("https://example.com/plugins/{id}-{version}.wasm"),
        wasm_sha256: "a".repeat(64),
        sig: "remotease:c2ln".to_string(),
        abi: 1,
        required_caps: vec!["ssh.exec".to_string()],
        description: "Fixture".to_string(),
        homepage: None,
    }
}

/// `"<key-id>:<base64-ed25519>"` over the canonical index bytes.
fn sign_index(key: &SigningKey, generated_at: i64, entries: &[PluginIndexEntry]) -> String {
    let sig = key.sign(&index_sig_message(generated_at, entries));
    format!("release:{}", B64.encode(sig.to_bytes()))
}

/// A well-formed, correctly signed `plugins-index.json` body.
fn signed_body(key: &SigningKey, generated_at: i64, entries: &[PluginIndexEntry]) -> String {
    json!({
        "generated_at": generated_at,
        "entries": entries,
        "signature": sign_index(key, generated_at, entries),
    })
    .to_string()
}

/// Index-fetch seam: replays queued results, counts calls so the
/// five-minute cache is observable.
#[derive(Default)]
struct FakeIndexFetch {
    results: Mutex<Vec<Result<Vec<u8>, CapabilityError>>>,
    calls: Mutex<usize>,
}

impl FakeIndexFetch {
    fn body(body: String) -> Self {
        Self {
            results: Mutex::new(vec![Ok(body.into_bytes())]),
            calls: Mutex::new(0),
        }
    }
}

#[async_trait::async_trait]
impl IndexFetch for FakeIndexFetch {
    async fn fetch(&self, _url: &str) -> Result<Vec<u8>, CapabilityError> {
        *self.calls.lock().unwrap() += 1;
        let mut results = self.results.lock().unwrap();
        if results.len() > 1 {
            results.remove(0)
        } else {
            results[0].clone()
        }
    }
}

/// Wasm-download seam: writes the bytes mapped to `url` into `dest`,
/// like the streaming prod fetch — and records every URL asked for.
#[derive(Default)]
struct FakeWasmFetch {
    blobs: HashMap<String, Vec<u8>>,
    calls: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl WasmFetch for FakeWasmFetch {
    async fn fetch(&self, url: &str, dest: &Path) -> Result<(), CapabilityError> {
        self.calls.lock().unwrap().push(url.to_string());
        match self.blobs.get(url) {
            Some(bytes) => {
                std::fs::write(dest, bytes).map_err(|e| CapabilityError::Internal(e.to_string()))
            }
            None => Err(CapabilityError::Unavailable(format!(
                "no fixture for {url}"
            ))),
        }
    }
}

/// Backend seam over a temp plugins dir + a scripted installed list —
/// `plugins()` doubles as the post-install rescan.
struct FakeAdmin {
    dir: PathBuf,
    listed: Mutex<Vec<PluginAdminEntry>>,
    /// Once `plugins()` has been called `at` times, these entries are
    /// returned instead — models the post-write rescan reflecting the
    /// new bytes while the job's mid-run recheck still sees the old
    /// install. (`None` = `listed` forever.)
    rescan: Mutex<Option<(usize, Vec<PluginAdminEntry>)>>,
    scans: Mutex<usize>,
    /// What `manifest_id` reports for the staged wasm — `None` derives
    /// it from the `.part` filename (honest bytes); a test sets this to
    /// model a wasm lying about its own plugin id.
    declared: Mutex<Option<String>>,
}

impl FakeAdmin {
    fn new(dir: &Path, listed: Vec<PluginAdminEntry>) -> Self {
        Self {
            dir: dir.to_path_buf(),
            listed: Mutex::new(listed),
            rescan: Mutex::new(None),
            scans: Mutex::new(0),
            declared: Mutex::new(None),
        }
    }

    /// Model a wasm whose manifest declares `id` — used to test the
    /// id-vs-catalog gate (e.g. catalog `evil` shipping manifest `victim`).
    fn declare_manifest_id(&self, id: &str) {
        *self.declared.lock().unwrap() = Some(id.to_string());
    }

    fn set_listed(&self, entries: Vec<PluginAdminEntry>) {
        *self.listed.lock().unwrap() = entries;
    }

    /// Return `entries` from the `at`+1-th `plugins()` call on — the
    /// scan that runs after the job's bytes landed.
    fn set_rescan(&self, at: usize, entries: Vec<PluginAdminEntry>) {
        *self.rescan.lock().unwrap() = Some((at, entries));
    }
}

#[async_trait::async_trait]
impl PluginRegistryBackend for FakeAdmin {
    async fn plugins(&self) -> Vec<PluginAdminEntry> {
        let scan = {
            let mut scans = self.scans.lock().unwrap();
            *scans += 1;
            *scans
        };
        if let Some((at, entries)) = &*self.rescan.lock().unwrap()
            && scan > *at
        {
            return entries.clone();
        }
        self.listed.lock().unwrap().clone()
    }

    fn plugins_dir(&self) -> PathBuf {
        self.dir.clone()
    }

    async fn manifest_id(&self, wasm_path: &Path) -> Result<String, CapabilityError> {
        if let Some(id) = self.declared.lock().unwrap().clone() {
            return Ok(id);
        }
        // The job stages to `.{id}-<rand>.wasm.part` — recover the id
        // the same way the real backend would from manifest eval.
        let name = wasm_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        name.trim_start_matches('.')
            .rsplit_once('-')
            .map(|(id, _)| id.to_string())
            .ok_or_else(|| CapabilityError::Internal(format!("no id in staged name {name}")))
    }
}

fn admin_entry(id: &str, version: &str, sha: &str) -> PluginAdminEntry {
    PluginAdminEntry {
        id: id.to_string(),
        name: "Installed".to_string(),
        version: version.to_string(),
        wasm_sha256: sha.to_string(),
        capabilities: vec![],
        required_caps: vec![],
        consented: false,
        verified_publisher: None,
        signature_invalid: false,
        awaiting_consent: false,
    }
}

/// Records each submitted job's meta + handler so a test can drive the
/// handler against a stub [`JobRun`].
#[derive(Default)]
struct CapturingJobs {
    submissions: Mutex<Vec<(Arc<dyn JobHandler>, JobMeta)>>,
}

#[async_trait::async_trait]
impl JobsHandle for CapturingJobs {
    async fn submit(
        &self,
        handler: Arc<dyn JobHandler>,
        meta: JobMeta,
    ) -> Result<i64, CapabilityError> {
        self.submissions.lock().unwrap().push((handler, meta));
        Ok(self.submissions.lock().unwrap().len() as i64)
    }

    async fn approve(&self, _job_id: i64) -> Result<(), CapabilityError> {
        Ok(())
    }

    async fn active_jobs(&self, _capabilities: &[String]) -> Result<usize, CapabilityError> {
        Ok(0)
    }
}

struct StubJob {
    logs: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl JobRun for StubJob {
    async fn checkpoint(&self, _step: &str) -> Result<(), CapabilityError> {
        Ok(())
    }

    async fn log(&self, line: &str) -> Result<(), CapabilityError> {
        self.logs.lock().unwrap().push(line.to_string());
        Ok(())
    }

    async fn step(&self, _name: &str, _status: StepStatus) -> Result<(), CapabilityError> {
        Ok(())
    }
}

struct Harness {
    dir: TempDir,
    ctx: CallCtx,
    jobs: Arc<CapturingJobs>,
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
    let jobs = Arc::new(CapturingJobs::default());
    let registry = Registry::new(inventory.clone(), secrets.clone(), jobs.clone());
    Harness {
        ctx: CallCtx {
            actor: Actor::Human,
            registry,
            inventory,
            secrets,
            jobs: jobs.clone(),
            in_job: None,
        },
        dir,
        jobs,
    }
}

fn client_with(key: &SigningKey, body: String) -> (Arc<PluginIndexClient>, Arc<FakeIndexFetch>) {
    let fetch = Arc::new(FakeIndexFetch::body(body));
    let client = Arc::new(
        PluginIndexClient::with_fetch(
            "https://example.com/plugins-index.json",
            fetch.clone(),
            key.verifying_key(),
        )
        .unwrap(),
    );
    (client, fetch)
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

// ------------------------------------------------------------------
// plugin.index
// ------------------------------------------------------------------

#[test]
fn index_client_refuses_non_https_url() {
    // The configured catalog URL is a trust root — the index decides
    // which wasm_url+sha256+sig an install lands — so it is https-only
    // like every `wasm_url` it carries. Loopback gets no exception:
    // tests inject fetch seams, they never need a real http index URL.
    for url in [
        "http://example.com/plugins-index.json",
        "http://localhost:7480/plugins-index.json",
        "http://127.0.0.1:9/plugins-index.json",
        "ftp://example.com/plugins-index.json",
        "plugins-index.json",
        "https://",
        "https:// ",
    ] {
        let err = PluginIndexClient::new(url)
            .err()
            .unwrap_or_else(|| panic!("{url} must be refused"));
        assert!(
            matches!(err, CapabilityError::InvalidInput(ref m) if m == "plugin_index_url must be https"),
            "{url}: {err:?}"
        );
        let err = PluginIndexClient::with_fetch(
            url,
            Arc::new(FakeIndexFetch::default()),
            fixture_key().verifying_key(),
        )
        .err()
        .unwrap_or_else(|| panic!("{url} must be refused"));
        assert!(
            matches!(err, CapabilityError::InvalidInput(ref m) if m == "plugin_index_url must be https"),
            "{url}: {err:?}"
        );
    }
}

#[test]
fn index_client_accepts_https_url() {
    let client = PluginIndexClient::new("https://example.com/plugins-index.json")
        .expect("https index URL constructs");
    assert_eq!(client.url(), "https://example.com/plugins-index.json");
    // A self-hosted catalog on a loopback https origin is allowed —
    // the gate is on the scheme, not the host.
    PluginIndexClient::with_fetch(
        "https://localhost:7480/plugins-index.json",
        Arc::new(FakeIndexFetch::default()),
        fixture_key().verifying_key(),
    )
    .expect("https loopback index URL constructs");
}

#[tokio::test]
async fn plugin_index_returns_verified_entries() {
    let key = fixture_key();
    let entries = vec![entry("vps-harden", "1.2.3")];
    let (client, _fetch) = client_with(&key, signed_body(&key, 1_700_000_000, &entries));
    let h = harness().await;
    let out = PluginIndexCapability::new(client)
        .call(&h.ctx, json!({}))
        .await
        .unwrap();
    assert_eq!(out["generated_at"], 1_700_000_000);
    assert_eq!(out["source"], "https://example.com/plugins-index.json");
    assert_eq!(out["entries"][0]["id"], "vps-harden");
    // The catalog's own `signature` field is verified, not forwarded —
    // the caller sees entries, not signing material.
    assert!(out["entries"][0].get("signature").is_none());
}

#[tokio::test]
async fn plugin_index_caches_verified_index() {
    let key = fixture_key();
    let entries = vec![entry("a", "1.0.0")];
    let (client, fetch) = client_with(&key, signed_body(&key, 1, &entries));
    let h = harness().await;
    let cap = PluginIndexCapability::new(client);
    cap.call(&h.ctx, json!({})).await.unwrap();
    cap.call(&h.ctx, json!({})).await.unwrap();
    assert_eq!(
        *fetch.calls.lock().unwrap(),
        1,
        "a second browse inside the TTL must reuse the verified index"
    );
}

#[tokio::test]
async fn plugin_index_unreachable_is_unavailable() {
    let fetch = Arc::new(FakeIndexFetch {
        results: Mutex::new(vec![Err(CapabilityError::Unavailable(
            "connection refused".to_string(),
        ))]),
        calls: Mutex::new(0),
    });
    let client = Arc::new(
        PluginIndexClient::with_fetch(
            "https://example.com/i.json",
            fetch,
            fixture_key().verifying_key(),
        )
        .unwrap(),
    );
    let h = harness().await;
    let err = PluginIndexCapability::new(client)
        .call(&h.ctx, json!({}))
        .await
        .unwrap_err();
    assert!(
        matches!(err, CapabilityError::Unavailable(_)),
        "an unreachable index is Unavailable: {err:?}"
    );
}

#[tokio::test]
async fn plugin_index_fails_closed_on_bad_signature() {
    // A correctly-shaped index signed by the WRONG key is an error,
    // never a partial-trust fallback.
    let signer = SigningKey::from_bytes(&[9u8; 32]);
    let trusted = fixture_key();
    let body = signed_body(&signer, 1, &[entry("a", "1.0.0")]);
    let (client, _fetch) = {
        let fetch = Arc::new(FakeIndexFetch::body(body));
        (
            Arc::new(
                PluginIndexClient::with_fetch(
                    "https://example.com/i.json",
                    fetch.clone(),
                    trusted.verifying_key(),
                )
                .unwrap(),
            ),
            fetch,
        )
    };
    let h = harness().await;
    let err = PluginIndexCapability::new(client)
        .call(&h.ctx, json!({}))
        .await
        .unwrap_err();
    assert!(
        matches!(err, CapabilityError::InvalidInput(_)),
        "unverifiable index: {err:?}"
    );
}

// ------------------------------------------------------------------
// plugin.install
// ------------------------------------------------------------------

#[tokio::test]
async fn plugin_install_unknown_id_is_not_found() {
    let key = fixture_key();
    let (client, _f) = client_with(&key, signed_body(&key, 1, &[entry("a", "1.0.0")]));
    let h = harness().await;
    let plugins_dir = h.dir.path().join("plugins");
    let admin = Arc::new(FakeAdmin::new(&plugins_dir, vec![]));
    let wasm = Arc::new(FakeWasmFetch::default());
    let err = PluginInstallCapability::new(client, wasm, admin)
        .call(&h.ctx, json!({ "plugin_id": "ghost" }))
        .await
        .unwrap_err();
    assert!(matches!(err, CapabilityError::NotFound(_)), "{err:?}");
}

#[tokio::test]
async fn plugin_install_refuses_already_installed() {
    let key = fixture_key();
    let (client, _f) = client_with(&key, signed_body(&key, 1, &[entry("a", "1.0.0")]));
    let h = harness().await;
    let plugins_dir = h.dir.path().join("plugins");
    // The installed-list rescan already reports `a` — install must not
    // clobber it; plugin.update is the same-id path.
    let admin = Arc::new(FakeAdmin::new(
        &plugins_dir,
        vec![admin_entry("a", "1.0.0", &"b".repeat(64))],
    ));
    let wasm = Arc::new(FakeWasmFetch::default());
    let err = PluginInstallCapability::new(client, wasm, admin)
        .call(&h.ctx, json!({ "plugin_id": "a" }))
        .await
        .unwrap_err();
    assert!(
        matches!(err, CapabilityError::InvalidInput(_)),
        "install over an existing install must refuse: {err:?}"
    );
}

/// True when no job was submitted — the refuse-path tests assert the
/// capability failed before ever staging a job.
fn jobs_empty(jobs: &Arc<CapturingJobs>) -> bool {
    jobs.submissions.lock().unwrap().is_empty()
}

/// Drive one submitted install/update job to completion and return its
/// result JSON.
async fn run_job(h: &Harness, jobs: &Arc<CapturingJobs>) -> Result<Value, CapabilityError> {
    let (handler, _meta) = jobs.submissions.lock().unwrap().remove(0);
    let job = StubJob {
        logs: Mutex::new(Vec::new()),
    };
    handler.run(&h.ctx, &job).await
}

#[tokio::test]
async fn plugin_install_job_stages_verified_bytes_and_reports_state() {
    let key = fixture_key();
    let wasm_bytes = b"fake wasm bytes".to_vec();
    let mut e = entry("vps-harden", "1.2.3");
    e.wasm_sha256 = sha256_hex(&wasm_bytes);
    let (client, _f) = client_with(&key, signed_body(&key, 1, &[e.clone()]));
    let h = harness().await;
    let jobs = h.jobs.clone();
    let plugins_dir = h.dir.path().join("plugins");
    let admin = Arc::new(FakeAdmin::new(&plugins_dir, vec![]));
    let wasm = Arc::new(FakeWasmFetch {
        blobs: HashMap::from([(e.wasm_url.clone(), wasm_bytes.clone())]),
        calls: Mutex::new(Vec::new()),
    });
    let cap = PluginInstallCapability::new(client, wasm.clone(), admin.clone());
    let out = cap
        .call(&h.ctx, json!({ "plugin_id": "vps-harden" }))
        .await
        .unwrap();
    assert_eq!(out["job_id"], 1);

    // The post-install rescan reports the untrusted publisher's
    // signature as signature_invalid — install stages bytes, consent
    // decides execution. Scans 1–3 (submit check, pre-download,
    // under-lock) still see the empty installed list; scan 4 is the
    // post-commit rescan.
    let mut scanned = admin_entry("vps-harden", "1.2.3", &e.wasm_sha256);
    scanned.signature_invalid = true;
    admin.set_rescan(3, vec![scanned]);

    let result = run_job(&h, &jobs).await.unwrap();
    let dest = plugins_dir.join("vps-harden.wasm");
    assert_eq!(std::fs::read(&dest).unwrap(), wasm_bytes);
    let sig = std::fs::read_to_string(plugins_dir.join("vps-harden.wasm.sig")).unwrap();
    assert_eq!(sig.trim(), e.sig);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert_eq!(result["plugin_id"], "vps-harden");
    assert_eq!(result["version"], "1.2.3");
    assert_eq!(result["signature"], "signature_invalid");
    assert_eq!(
        wasm.calls.lock().unwrap().as_slice(),
        &[e.wasm_url.clone()],
        "the download went to the entry's wasm_url"
    );
}

#[tokio::test]
async fn plugin_install_sha_mismatch_writes_nothing() {
    let key = fixture_key();
    let mut e = entry("a", "1.0.0");
    e.wasm_sha256 = "0".repeat(64); // fixture bytes will not match
    let (client, _f) = client_with(&key, signed_body(&key, 1, &[e.clone()]));
    let h = harness().await;
    let jobs = h.jobs.clone();
    let plugins_dir = h.dir.path().join("plugins");
    let admin = Arc::new(FakeAdmin::new(&plugins_dir, vec![]));
    let wasm = Arc::new(FakeWasmFetch {
        blobs: HashMap::from([(e.wasm_url.clone(), b"not the pinned bytes".to_vec())]),
        calls: Mutex::new(Vec::new()),
    });
    PluginInstallCapability::new(client, wasm, admin)
        .call(&h.ctx, json!({ "plugin_id": "a" }))
        .await
        .unwrap();
    let err = run_job(&h, &jobs).await.unwrap_err();
    assert!(
        matches!(err, CapabilityError::InvalidInput(_)),
        "sha mismatch: {err:?}"
    );
    assert!(
        !plugins_dir.join("a.wasm").exists(),
        "no byte lands in plugins/ on a failed sha check"
    );
}

#[tokio::test]
async fn plugin_install_refuses_wasm_declaring_another_id() {
    // Catalog entry `evil` ships a wasm whose own manifest declares
    // `victim`. The loader keys on the manifest id, so installing it as
    // `evil.wasm` would shadow the real `victim` plugin on rescan —
    // its signature verdict (unsigned here) would win and flip the
    // real plugin to signature_invalid. The job must refuse BEFORE
    // any byte lands.
    let key = fixture_key();
    let wasm_bytes = b"wasm declaring victim".to_vec();
    let mut e = entry("evil", "1.0.0");
    e.wasm_sha256 = sha256_hex(&wasm_bytes);
    let (client, _f) = client_with(&key, signed_body(&key, 1, &[e.clone()]));
    let h = harness().await;
    let jobs = h.jobs.clone();
    let plugins_dir = h.dir.path().join("plugins");
    let admin = Arc::new(FakeAdmin::new(&plugins_dir, vec![]));
    admin.declare_manifest_id("victim");
    let wasm = Arc::new(FakeWasmFetch {
        blobs: HashMap::from([(e.wasm_url.clone(), wasm_bytes.clone())]),
        calls: Mutex::new(Vec::new()),
    });
    PluginInstallCapability::new(client, wasm, admin)
        .call(&h.ctx, json!({ "plugin_id": "evil" }))
        .await
        .unwrap();
    let err = run_job(&h, &jobs).await.unwrap_err();
    assert!(
        matches!(err, CapabilityError::InvalidInput(_)),
        "foreign manifest id must refuse: {err:?}"
    );
    assert!(
        !plugins_dir.join("evil.wasm").exists(),
        "no byte lands in plugins/ on a manifest-id mismatch"
    );
    // The staged .part was cleaned up too.
    assert_eq!(
        std::fs::read_dir(&plugins_dir)
            .map(|d| d.count())
            .unwrap_or(0),
        0,
        "plugins/ stays empty — .part guard cleaned up"
    );
}

#[tokio::test]
async fn plugin_install_job_refuses_to_clobber() {
    // The file appeared between the submit-time installed-list check
    // and the job run — the job still refuses to overwrite it.
    let key = fixture_key();
    let wasm_bytes = b"new bytes".to_vec();
    let mut e = entry("a", "1.0.0");
    e.wasm_sha256 = sha256_hex(&wasm_bytes);
    let (client, _f) = client_with(&key, signed_body(&key, 1, &[e.clone()]));
    let h = harness().await;
    let jobs = h.jobs.clone();
    let plugins_dir = h.dir.path().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(plugins_dir.join("a.wasm"), b"occupant").unwrap();
    let admin = Arc::new(FakeAdmin::new(&plugins_dir, vec![]));
    let wasm = Arc::new(FakeWasmFetch {
        blobs: HashMap::from([(e.wasm_url.clone(), wasm_bytes)]),
        calls: Mutex::new(Vec::new()),
    });
    PluginInstallCapability::new(client, wasm, admin)
        .call(&h.ctx, json!({ "plugin_id": "a" }))
        .await
        .unwrap();
    let err = run_job(&h, &jobs).await.unwrap_err();
    assert!(
        matches!(err, CapabilityError::InvalidInput(_)),
        "clobber: {err:?}"
    );
    assert_eq!(
        std::fs::read(plugins_dir.join("a.wasm")).unwrap(),
        b"occupant"
    );
}

// ------------------------------------------------------------------
// plugin.outdated
// ------------------------------------------------------------------

#[tokio::test]
async fn plugin_outdated_reports_outdated_and_drifted() {
    let key = fixture_key();
    let entries = vec![
        entry("old", "2.0.0"),
        entry("drift", "1.0.0"),
        entry("same", "1.0.0"),
    ];
    let (client, _f) = client_with(&key, signed_body(&key, 1, &entries));
    let h = harness().await;
    let plugins_dir = h.dir.path().join("plugins");
    let admin = Arc::new(FakeAdmin::new(
        &plugins_dir,
        vec![
            admin_entry("old", "1.0.0", &"a".repeat(64)),
            // same version, different sha → drifted (a re-signed or
            // locally-tampered install — reported, never auto-updated)
            admin_entry("drift", "1.0.0", &"b".repeat(64)),
            admin_entry("same", "1.0.0", &"a".repeat(64)),
        ],
    ));
    let out = PluginOutdatedCapability::new(client, admin)
        .call(&h.ctx, json!({}))
        .await
        .unwrap();
    let updates = out["updates"].as_array().unwrap();
    let by_id: HashMap<&str, &Value> = updates
        .iter()
        .map(|u| (u["plugin_id"].as_str().unwrap(), u))
        .collect();
    assert_eq!(by_id["old"]["kind"], "outdated");
    assert_eq!(by_id["old"]["installed_version"], "1.0.0");
    assert_eq!(by_id["old"]["latest_version"], "2.0.0");
    assert_eq!(by_id["drift"]["kind"], "drifted");
    assert!(
        !by_id.contains_key("same"),
        "an up-to-date plugin is not an update row"
    );
}

// ------------------------------------------------------------------
// plugin.update
// ------------------------------------------------------------------

#[tokio::test]
async fn plugin_update_requires_installed() {
    let key = fixture_key();
    let (client, _f) = client_with(&key, signed_body(&key, 1, &[entry("a", "2.0.0")]));
    let h = harness().await;
    let plugins_dir = h.dir.path().join("plugins");
    let admin = Arc::new(FakeAdmin::new(&plugins_dir, vec![]));
    let wasm = Arc::new(FakeWasmFetch::default());
    let err = PluginUpdateCapability::new(client, wasm, admin)
        .call(&h.ctx, json!({ "plugin_id": "a" }))
        .await
        .unwrap_err();
    assert!(
        matches!(err, CapabilityError::NotFound(_)),
        "update on a not-installed plugin: {err:?}"
    );
}

#[tokio::test]
async fn plugin_update_refuses_drifted() {
    let key = fixture_key();
    let e = entry("a", "1.0.0");
    let (client, _f) = client_with(&key, signed_body(&key, 1, &[e]));
    let h = harness().await;
    let jobs = h.jobs.clone();
    let plugins_dir = h.dir.path().join("plugins");
    // Installed sha differs from the index sha for the SAME version —
    // local tampering or a re-signed release; a human must intervene.
    let admin = Arc::new(FakeAdmin::new(
        &plugins_dir,
        vec![admin_entry("a", "1.0.0", &"f".repeat(64))],
    ));
    let wasm = Arc::new(FakeWasmFetch::default());
    let err = PluginUpdateCapability::new(client, wasm, admin)
        .call(&h.ctx, json!({ "plugin_id": "a" }))
        .await
        .unwrap_err();
    assert!(
        matches!(err, CapabilityError::InvalidInput(_)),
        "drifted update must refuse: {err:?}"
    );
    assert!(
        jobs.submissions.lock().unwrap().is_empty(),
        "a drifted install is never even staged"
    );
}

#[tokio::test]
async fn plugin_update_overwrites_same_id() {
    let key = fixture_key();
    let wasm_bytes = b"version two bytes".to_vec();
    let mut e = entry("a", "2.0.0");
    e.wasm_sha256 = sha256_hex(&wasm_bytes);
    let (client, _f) = client_with(&key, signed_body(&key, 1, &[e.clone()]));
    let h = harness().await;
    let jobs = h.jobs.clone();
    let plugins_dir = h.dir.path().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(plugins_dir.join("a.wasm"), b"version one").unwrap();
    let admin = Arc::new(FakeAdmin::new(
        &plugins_dir,
        vec![admin_entry("a", "1.0.0", &sha256_hex(b"version one"))],
    ));
    let wasm = Arc::new(FakeWasmFetch {
        blobs: HashMap::from([(e.wasm_url.clone(), wasm_bytes.clone())]),
        calls: Mutex::new(Vec::new()),
    });
    PluginUpdateCapability::new(client, wasm, admin.clone())
        .call(&h.ctx, json!({ "plugin_id": "a" }))
        .await
        .unwrap();
    // The post-write rescan reports the new version+signature — the
    // mid-run rechecks (pre-download + under-lock, scans 2–3) still
    // see the old 1.0.0 install; scan 4 is the post-commit rescan.
    let mut scanned = admin_entry("a", "2.0.0", &e.wasm_sha256);
    scanned.verified_publisher = Some("remotease".to_string());
    admin.set_rescan(3, vec![scanned]);
    let result = run_job(&h, &jobs).await.unwrap();
    assert_eq!(
        std::fs::read(plugins_dir.join("a.wasm")).unwrap(),
        wasm_bytes
    );
    assert_eq!(result["signature"], "verified");
    assert_eq!(result["publisher"], "remotease");
}

#[tokio::test]
async fn plugin_update_refuses_when_catalog_is_not_newer() {
    // Installed version + sha match the catalog's latest exactly —
    // there is nothing newer, so update must refuse instead of running
    // a no-op reinstall.
    let key = fixture_key();
    let sha = sha256_hex(b"same bytes");
    let mut e = entry("a", "2.0.0");
    e.wasm_sha256 = sha.clone();
    let (client, _f) = client_with(&key, signed_body(&key, 1, &[e]));
    let h = harness().await;
    let plugins_dir = h.dir.path().join("plugins");
    let admin = Arc::new(FakeAdmin::new(
        &plugins_dir,
        vec![admin_entry("a", "2.0.0", &sha)],
    ));
    let wasm = Arc::new(FakeWasmFetch::default());
    let err = PluginUpdateCapability::new(client, wasm, admin)
        .call(&h.ctx, json!({ "plugin_id": "a" }))
        .await
        .unwrap_err();
    assert!(
        matches!(err, CapabilityError::InvalidInput(_)),
        "up-to-date update must refuse: {err:?}"
    );
    assert!(
        jobs_empty(&h.jobs),
        "an up-to-date plugin is never even staged"
    );
}

#[tokio::test]
async fn plugin_update_refuses_downgrade() {
    // Installed 3.0.0 while the catalog's newest entry is 2.0.0 —
    // proceeding would silently downgrade.
    let key = fixture_key();
    let (client, _f) = client_with(&key, signed_body(&key, 1, &[entry("a", "2.0.0")]));
    let h = harness().await;
    let plugins_dir = h.dir.path().join("plugins");
    let admin = Arc::new(FakeAdmin::new(
        &plugins_dir,
        vec![admin_entry("a", "3.0.0", &"f".repeat(64))],
    ));
    let wasm = Arc::new(FakeWasmFetch::default());
    let err = PluginUpdateCapability::new(client, wasm, admin)
        .call(&h.ctx, json!({ "plugin_id": "a" }))
        .await
        .unwrap_err();
    assert!(
        matches!(err, CapabilityError::InvalidInput(_)),
        "a downgrade must refuse: {err:?}"
    );
    assert!(jobs_empty(&h.jobs), "a downgrade is never even staged");
}

#[tokio::test]
async fn plugin_update_refuses_unparseable_installed_version() {
    // An installed version that isn't semver can't be ordered against
    // the catalog — drift and update checks fail closed, not open.
    let key = fixture_key();
    let (client, _f) = client_with(&key, signed_body(&key, 1, &[entry("a", "2.0.0")]));
    let h = harness().await;
    let plugins_dir = h.dir.path().join("plugins");
    let admin = Arc::new(FakeAdmin::new(
        &plugins_dir,
        vec![admin_entry("a", "dev-build", &"f".repeat(64))],
    ));
    let wasm = Arc::new(FakeWasmFetch::default());
    let err = PluginUpdateCapability::new(client, wasm, admin)
        .call(&h.ctx, json!({ "plugin_id": "a" }))
        .await
        .unwrap_err();
    assert!(
        matches!(err, CapabilityError::InvalidInput(_)),
        "a non-semver installed version must refuse: {err:?}"
    );
}

#[tokio::test]
async fn plugin_update_job_rechecks_version_at_run() {
    // Submitted while 1.0.0 was installed (catalog 2.0.0 — a legal
    // update), but the plugin moved to 3.0.0 before the job ran: the
    // in-job recheck still refuses the downgrade.
    let key = fixture_key();
    let wasm_bytes = b"catalog bytes".to_vec();
    let mut e = entry("a", "2.0.0");
    e.wasm_sha256 = sha256_hex(&wasm_bytes);
    let (client, _f) = client_with(&key, signed_body(&key, 1, &[e.clone()]));
    let h = harness().await;
    let jobs = h.jobs.clone();
    let plugins_dir = h.dir.path().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(plugins_dir.join("a.wasm"), b"installed").unwrap();
    let admin = Arc::new(FakeAdmin::new(
        &plugins_dir,
        vec![admin_entry("a", "1.0.0", &sha256_hex(b"installed"))],
    ));
    let wasm = Arc::new(FakeWasmFetch {
        blobs: HashMap::from([(e.wasm_url.clone(), wasm_bytes)]),
        calls: Mutex::new(Vec::new()),
    });
    PluginUpdateCapability::new(client, wasm, admin.clone())
        .call(&h.ctx, json!({ "plugin_id": "a" }))
        .await
        .unwrap();
    // The installed set moved before the job ran.
    admin.set_listed(vec![admin_entry("a", "3.0.0", &sha256_hex(b"installed"))]);
    let err = run_job(&h, &jobs).await.unwrap_err();
    assert!(
        matches!(err, CapabilityError::InvalidInput(_)),
        "in-job recheck must refuse the now-downgrade: {err:?}"
    );
    assert_eq!(
        std::fs::read(plugins_dir.join("a.wasm")).unwrap(),
        b"installed"
    );
}

// ------------------------------------------------------------------
// broken install — .wasm on disk that fails manifest eval
// ------------------------------------------------------------------

#[tokio::test]
async fn plugin_update_repairs_broken_install() {
    // A `.wasm` on disk that fails manifest eval is invisible to
    // plugins(): install refuses to clobber it and update's installed
    // check can't see it — update is the capability-level repair path
    // that re-stages the id from the verified index.
    let key = fixture_key();
    let wasm_bytes = b"repaired bytes".to_vec();
    let mut e = entry("a", "2.0.0");
    e.wasm_sha256 = sha256_hex(&wasm_bytes);
    let (client, _f) = client_with(&key, signed_body(&key, 1, &[e.clone()]));
    let h = harness().await;
    let jobs = h.jobs.clone();
    let plugins_dir = h.dir.path().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(plugins_dir.join("a.wasm"), b"corrupt bytes").unwrap();
    // Broken install: the file exists but plugins() reports nothing.
    let admin = Arc::new(FakeAdmin::new(&plugins_dir, vec![]));
    let wasm = Arc::new(FakeWasmFetch {
        blobs: HashMap::from([(e.wasm_url.clone(), wasm_bytes.clone())]),
        calls: Mutex::new(Vec::new()),
    });
    PluginUpdateCapability::new(client, wasm, admin.clone())
        .call(&h.ctx, json!({ "plugin_id": "a" }))
        .await
        .unwrap();
    // The post-repair rescan sees the fixed plugin; the job's mid-run
    // recheck still sees the broken (unlisted) state.
    admin.set_rescan(3, vec![admin_entry("a", "2.0.0", &e.wasm_sha256)]);
    let result = run_job(&h, &jobs).await.unwrap();
    assert_eq!(
        std::fs::read(plugins_dir.join("a.wasm")).unwrap(),
        wasm_bytes,
        "the broken install was overwritten from the catalog"
    );
    assert_eq!(result["listed"], true);
}

#[tokio::test]
async fn plugin_update_job_removed_entirely_is_not_found() {
    // Submitted while the plugin was listed, then it vanished — the
    // file gone means no repair path either; the job fails NotFound.
    let key = fixture_key();
    let wasm_bytes = b"catalog bytes".to_vec();
    let mut e = entry("a", "2.0.0");
    e.wasm_sha256 = sha256_hex(&wasm_bytes);
    let (client, _f) = client_with(&key, signed_body(&key, 1, &[e.clone()]));
    let h = harness().await;
    let jobs = h.jobs.clone();
    let plugins_dir = h.dir.path().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(plugins_dir.join("a.wasm"), b"installed").unwrap();
    let admin = Arc::new(FakeAdmin::new(
        &plugins_dir,
        vec![admin_entry("a", "1.0.0", &sha256_hex(b"installed"))],
    ));
    let wasm = Arc::new(FakeWasmFetch {
        blobs: HashMap::from([(e.wasm_url.clone(), wasm_bytes)]),
        calls: Mutex::new(Vec::new()),
    });
    PluginUpdateCapability::new(client, wasm, admin.clone())
        .call(&h.ctx, json!({ "plugin_id": "a" }))
        .await
        .unwrap();
    admin.set_listed(vec![]);
    std::fs::remove_file(plugins_dir.join("a.wasm")).unwrap();
    let err = run_job(&h, &jobs).await.unwrap_err();
    assert!(
        matches!(err, CapabilityError::NotFound(_)),
        "a plugin removed before the job ran: {err:?}"
    );
}

#[tokio::test]
async fn plugin_update_under_lock_recheck_refuses_late_downgrade() {
    // The overlapping-jobs scenario: this update was planned against
    // 1.0.0 → 2.0.0, but a sibling job already landed 2.0.0 (or newer)
    // while this one downloaded. The recheck under the stage lock sees
    // the fresh installed list and refuses — the file is untouched.
    let key = fixture_key();
    let wasm_bytes = b"version two bytes".to_vec();
    let mut e = entry("a", "2.0.0");
    e.wasm_sha256 = sha256_hex(&wasm_bytes);
    let (client, _f) = client_with(&key, signed_body(&key, 1, &[e.clone()]));
    let h = harness().await;
    let jobs = h.jobs.clone();
    let plugins_dir = h.dir.path().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(plugins_dir.join("a.wasm"), b"installed").unwrap();
    let admin = Arc::new(FakeAdmin::new(
        &plugins_dir,
        vec![admin_entry("a", "1.0.0", &sha256_hex(b"installed"))],
    ));
    let wasm = Arc::new(FakeWasmFetch {
        blobs: HashMap::from([(e.wasm_url.clone(), wasm_bytes)]),
        calls: Mutex::new(Vec::new()),
    });
    PluginUpdateCapability::new(client, wasm, admin.clone())
        .call(&h.ctx, json!({ "plugin_id": "a" }))
        .await
        .unwrap();
    // Scans 1–2 (submit + pre-download) see 1.0.0; the under-lock
    // recheck (scan 3) sees the sibling's just-committed 2.0.0.
    admin.set_rescan(2, vec![admin_entry("a", "2.0.0", &e.wasm_sha256)]);
    let err = run_job(&h, &jobs).await.unwrap_err();
    assert!(
        matches!(err, CapabilityError::InvalidInput(_)),
        "under-lock recheck must refuse the now-non-upgrade: {err:?}"
    );
    assert_eq!(
        std::fs::read(plugins_dir.join("a.wasm")).unwrap(),
        b"installed",
        "the late job must not overwrite what the sibling committed"
    );
}

// ------------------------------------------------------------------
// credential hygiene — fetch errors and index output never leak URLs
// ------------------------------------------------------------------

/// A loopback port that is guaranteed closed — the connect that
/// follows is refused instantly, no real network involved.
async fn refused_port() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

/// A loopback HTTP/1.1 server that 500s every request — exercises the
/// `error_for_status` path of the prod fetches without a real network.
async fn http_500_port() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt as _};
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n")
                    .await;
            });
        }
    });
    port
}

/// reqwest's `Error` Display embeds the full request URL — userinfo
/// included. A credentialed `plugin_index_url`/`wasm_url` must never
/// leak through a 503 API body, a job error record, or a log line.
#[tokio::test]
async fn https_index_fetch_errors_never_echo_url_credentials() {
    // Transport failure (connection refused).
    let port = refused_port().await;
    let url = format!("https://user:secret@127.0.0.1:{port}/index.json");
    let err = HttpsIndexFetch.fetch(&url).await.unwrap_err();
    let msg = err.to_string();
    assert!(!msg.contains("user:secret"), "credentials leaked: {msg}");
    assert!(!msg.contains("secret"), "credentials leaked: {msg}");
    assert!(msg.contains("127.0.0.1"), "sanitized url lost: {msg}");

    // Transport failure again — the plain-HTTP fixture can't complete
    // a TLS handshake, so this exercises the same fetch_failed path a
    // mid-request failure would (error display must never echo creds).
    let port = http_500_port().await;
    let url = format!("https://user:secret@127.0.0.1:{port}/index.json");
    let err = HttpsIndexFetch.fetch(&url).await.unwrap_err();
    let msg = err.to_string();
    assert!(!msg.contains("user:secret"), "credentials leaked: {msg}");
    assert!(!msg.contains("secret"), "credentials leaked: {msg}");
}

#[tokio::test]
async fn https_wasm_fetch_errors_never_echo_url_credentials() {
    let dir = tempdir().unwrap();
    let dest = dir.path().join("a.wasm.part");

    // Transport failure (connection refused).
    let port = refused_port().await;
    let url = format!("https://user:secret@127.0.0.1:{port}/a.wasm");
    let err = HttpsWasmFetch.fetch(&url, &dest).await.unwrap_err();
    let msg = err.to_string();
    assert!(!msg.contains("user:secret"), "credentials leaked: {msg}");
    assert!(!msg.contains("secret"), "credentials leaked: {msg}");

    // Transport failure — the plain-HTTP fixture can't complete a TLS
    // handshake, exercising the same fetch_failed sanitization path.
    let port = http_500_port().await;
    let url = format!("https://user:secret@127.0.0.1:{port}/a.wasm");
    let err = HttpsWasmFetch.fetch(&url, &dest).await.unwrap_err();
    let msg = err.to_string();
    assert!(!msg.contains("user:secret"), "credentials leaked: {msg}");
    assert!(!msg.contains("secret"), "credentials leaked: {msg}");
}

#[tokio::test]
async fn plugin_index_sanitizes_wasm_url_credentials() {
    // A credentialed catalog `wasm_url` is trusted input for the
    // fetcher, but it must never be forwarded to callers — MCP agents
    // included. Output strips userinfo like `source` does.
    let key = fixture_key();
    let mut e = entry("a", "1.0.0");
    e.wasm_url = "https://user:secret@example.com/a.wasm".to_string();
    let (client, _f) = client_with(&key, signed_body(&key, 1, &[e]));
    let h = harness().await;
    let out = PluginIndexCapability::new(client)
        .call(&h.ctx, json!({}))
        .await
        .unwrap();
    let wasm_url = out["entries"][0]["wasm_url"].as_str().unwrap();
    assert_eq!(wasm_url, "https://example.com/a.wasm");
    let body = out.to_string();
    assert!(!body.contains("secret"), "credentials leaked: {body}");
}

#[tokio::test]
async fn plugin_update_removes_stale_sig_when_entry_is_unsigned() {
    // A catalog entry with no `sig` ships unsigned — a leftover `.sig`
    // from a signed install must not strand the update as
    // signature_invalid.
    let key = fixture_key();
    let wasm_bytes = b"unsigned update".to_vec();
    let mut e = entry("a", "2.0.0");
    e.wasm_sha256 = sha256_hex(&wasm_bytes);
    e.sig = String::new();
    let (client, _f) = client_with(&key, signed_body(&key, 1, &[e.clone()]));
    let h = harness().await;
    let jobs = h.jobs.clone();
    let plugins_dir = h.dir.path().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(plugins_dir.join("a.wasm"), b"version one").unwrap();
    std::fs::write(plugins_dir.join("a.wasm.sig"), "remotease:stale").unwrap();
    let admin = Arc::new(FakeAdmin::new(
        &plugins_dir,
        vec![admin_entry("a", "1.0.0", &sha256_hex(b"version one"))],
    ));
    let wasm = Arc::new(FakeWasmFetch {
        blobs: HashMap::from([(e.wasm_url.clone(), wasm_bytes)]),
        calls: Mutex::new(Vec::new()),
    });
    PluginUpdateCapability::new(client, wasm, admin.clone())
        .call(&h.ctx, json!({ "plugin_id": "a" }))
        .await
        .unwrap();
    admin.set_rescan(3, vec![admin_entry("a", "2.0.0", &e.wasm_sha256)]);
    let result = run_job(&h, &jobs).await.unwrap();
    assert!(!plugins_dir.join("a.wasm.sig").exists());
    assert_eq!(result["signature"], "unsigned");
}

// ------------------------------------------------------------------
// plugin.publishers — the trust-root listing the Plugins page's
// "verified publisher" hint derives from (M10 Task 3).
// ------------------------------------------------------------------

#[tokio::test]
async fn plugin_publishers_lists_trusted_names() {
    let h = harness().await;
    let store = h.ctx.inventory.publishers();
    store
        .add(&remotease_inventory::Publisher {
            name: "acme".to_string(),
            pubkey: B64.encode(fixture_key().verifying_key().to_bytes()),
            added_by: Some("human".to_string()),
            added_at: Some(1),
        })
        .await
        .unwrap();
    let out = remotease_platform_caps::plugin_admin::publishers_capability(store)
        .call(&h.ctx, json!({}))
        .await
        .unwrap();
    let pubs = out["publishers"].as_array().unwrap();
    assert_eq!(pubs.len(), 1);
    assert_eq!(pubs[0]["name"], "acme");
    // Public key material only — the same rows `plugins trust list`
    // prints; a pubkey is the verifying half, never secret.
    assert!(pubs[0]["pubkey"].is_string());
}

#[tokio::test]
async fn plugin_publishers_empty_store_lists_nothing() {
    let h = harness().await;
    let out =
        remotease_platform_caps::plugin_admin::publishers_capability(h.ctx.inventory.publishers())
            .call(&h.ctx, json!({}))
            .await
            .unwrap();
    assert_eq!(out["publishers"].as_array().unwrap().len(), 0);
}

// ------------------------------------------------------------------
// recover_staged_commits — rescan-time repair for a `commit_staged`
// swap interrupted mid-flight (crash/kill leaves .prev/.part behind).
// ------------------------------------------------------------------

#[tokio::test]
async fn recovery_restores_pair_when_new_bytes_never_landed() {
    let dir = tempdir().unwrap();
    let p = dir.path();
    // Crash after wasm→prev and sig→prev_sig, before the new wasm landed.
    std::fs::write(p.join("old.wasm.prev"), b"old-wasm").unwrap();
    std::fs::write(p.join("old.wasm.sig.prev"), b"old-sig").unwrap();
    std::fs::write(p.join("old.wasm.sig.part"), b"new-sig").unwrap();
    remotease_platform_caps::plugin_registry::recover_staged_commits(p).await;
    assert_eq!(std::fs::read(p.join("old.wasm")).unwrap(), b"old-wasm");
    assert_eq!(std::fs::read(p.join("old.wasm.sig")).unwrap(), b"old-sig");
    assert!(!p.join("old.wasm.prev").exists());
    assert!(!p.join("old.wasm.sig.prev").exists());
    assert!(!p.join("old.wasm.sig.part").exists());
}

#[tokio::test]
async fn recovery_lands_staged_sig_under_new_bytes() {
    let dir = tempdir().unwrap();
    let p = dir.path();
    // Crash after the new wasm landed, before sig.part→sig.
    std::fs::write(p.join("up.wasm"), b"new-wasm").unwrap();
    std::fs::write(p.join("up.wasm.prev"), b"old-wasm").unwrap();
    std::fs::write(p.join("up.wasm.sig.prev"), b"old-sig").unwrap();
    std::fs::write(p.join("up.wasm.sig.part"), b"new-sig").unwrap();
    remotease_platform_caps::plugin_registry::recover_staged_commits(p).await;
    assert_eq!(std::fs::read(p.join("up.wasm")).unwrap(), b"new-wasm");
    assert_eq!(std::fs::read(p.join("up.wasm.sig")).unwrap(), b"new-sig");
    assert!(!p.join("up.wasm.prev").exists());
    assert!(!p.join("up.wasm.sig.prev").exists());
    assert!(!p.join("up.wasm.sig.part").exists());
}

#[tokio::test]
async fn recovery_never_lands_new_sig_on_restored_old_bytes() {
    let dir = tempdir().unwrap();
    let p = dir.path();
    // Unsigned→signed update crashed between wasm→prev and sig→prev_sig:
    // restoring the old wasm must NOT adopt the new signature (it could
    // only fail verification and deny a working unsigned plugin).
    std::fs::write(p.join("mix.wasm.prev"), b"old-wasm").unwrap();
    std::fs::write(p.join("mix.wasm.sig.part"), b"new-sig").unwrap();
    remotease_platform_caps::plugin_registry::recover_staged_commits(p).await;
    assert_eq!(std::fs::read(p.join("mix.wasm")).unwrap(), b"old-wasm");
    assert!(!p.join("mix.wasm.sig").exists());
    assert!(!p.join("mix.wasm.sig.part").exists());
}

#[tokio::test]
async fn recovery_leaves_complete_pairs_alone() {
    let dir = tempdir().unwrap();
    let p = dir.path();
    std::fs::write(p.join("ok.wasm"), b"wasm").unwrap();
    std::fs::write(p.join("ok.wasm.sig"), b"sig").unwrap();
    remotease_platform_caps::plugin_registry::recover_staged_commits(p).await;
    assert_eq!(std::fs::read(p.join("ok.wasm")).unwrap(), b"wasm");
    assert_eq!(std::fs::read(p.join("ok.wasm.sig")).unwrap(), b"sig");
}
