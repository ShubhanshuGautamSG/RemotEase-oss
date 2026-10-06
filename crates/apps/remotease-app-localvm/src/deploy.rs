//! `localvm.deploy` — create and launch a VM as a durable job.
//!
//! The job: `detect` (a runnable hypervisor or a clean failure) →
//! `fetch` the image into the sha256-keyed cache → `disk` (qcow2 data
//! disk) → `launch` the daemonized QEMU → `record` the VM in `app_kv`.
//! A failure anywhere removes the VM's partial state dir — a half-made
//! VM must never linger as an apparently-deployed row.
//!
//! Not approval-gated: deploying spends only local disk/CPU the caller
//! explicitly asked for and destroys nothing (`flags.long_running`
//! only). `localvm.destroy` carries the destructive gate.

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use remotease_registry::{
    CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, JobHandler, JobMeta,
    JobRun, input_hash,
};
use serde_json::{Value, json};

use crate::core::{self, VmRecord};
use crate::host::{Host, cerr};

pub struct DeployCapability {
    pub host: Arc<Host>,
}

#[async_trait]
impl Capability for DeployCapability {
    fn name(&self) -> &'static str {
        "localvm.deploy"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::deploy();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            destructive: false,
            human_only: false,
            long_running: true,
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let spec = core::spec_from_input(&input).map_err(cerr)?;

        // Refuse a name collision up front — the job would only fail
        // later against the same row.
        if Host::find_record(&ctx.inventory, &spec.name)
            .await
            .map_err(cerr)?
            .is_some()
        {
            return Err(CapabilityError::InvalidInput(format!(
                "a VM named {:?} already exists — pick another name or destroy it first",
                spec.name
            )));
        }

        let job_id = ctx
            .jobs
            .submit(
                Arc::new(DeployJob {
                    host: self.host.clone(),
                    spec,
                }),
                JobMeta {
                    capability: self.name().to_string(),
                    input_hash: input_hash(&input),
                    actor: ctx.actor.clone(),
                    // Nothing is destroyed — no approval gate.
                    requires_approval: false,
                },
            )
            .await?;
        Ok(json!({ "job_id": job_id }))
    }
}

struct DeployJob {
    host: Arc<Host>,
    spec: core::VmSpec,
}

#[async_trait]
impl JobHandler for DeployJob {
    async fn run(&self, ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        let spec = &self.spec;
        job.log(&format!(
            "localvm.deploy {}: {} vCPU / {} MiB / {} GiB disk",
            spec.name, spec.cpus, spec.memory_mb, spec.disk_gb
        ))
        .await?;

        // Cleanup guard: any failure after the state dir exists wipes it
        // so `list`/`status` never see a phantom VM.
        let run = self.deploy_inner(ctx, job).await;
        if run.is_err() {
            let dir = self.host.vm_dir(&spec.name);
            if dir.exists() {
                let _ = tokio::fs::remove_dir_all(&dir).await;
            }
            let _ = self.host.delete_record(ctx, &spec.name).await;
        }
        run
    }

    fn destructive_steps(&self) -> Vec<String> {
        Vec::new()
    }
}

impl DeployJob {
    async fn deploy_inner(
        &self,
        ctx: &CallCtx,
        job: &dyn JobRun,
    ) -> Result<Value, CapabilityError> {
        let spec = &self.spec;

        job.checkpoint("detect").await?;
        let hv = self.host.hypervisor().map_err(cerr)?;
        job.log(&format!(
            "hypervisor: {} ({}), accel {}",
            hv.qemu_bin.display(),
            hv.qemu_img_bin.display(),
            hv.accel
        ))
        .await?;
        if hv.accel != "kvm" {
            job.log("note: no usable /dev/kvm — running under TCG emulation")
                .await?;
        }

        job.checkpoint("fetch").await?;
        let (image_path, image_sha256) = self.host.fetch_image(spec).await.map_err(cerr)?;
        job.log(&format!(
            "image: {} (sha256 {}…)",
            image_path.display(),
            &image_sha256[..16]
        ))
        .await?;

        job.checkpoint("disk").await?;
        let vm_dir = self.host.vm_dir(&spec.name);
        tokio::fs::create_dir_all(&vm_dir)
            .await
            .map_err(|e| cerr(core::CoreError::internal(format!("create vm dir: {e}"))))?;
        // State dir holds the QMP control socket — owner-only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                tokio::fs::set_permissions(&vm_dir, std::fs::Permissions::from_mode(0o700)).await;
        }
        self.host.create_disk(&hv, spec).await.map_err(cerr)?;
        job.log(&format!("data disk: {}G qcow2 (sparse)", spec.disk_gb))
            .await?;

        job.checkpoint("launch").await?;
        let in_use: HashSet<u16> = self
            .host
            .all_records(ctx)
            .await
            .map_err(cerr)?
            .iter()
            .map(|r| r.vnc_display)
            .collect();
        let vnc_display = Host::free_vnc_display(&in_use).map_err(cerr)?;
        let ssh_port = Host::free_tcp_port().map_err(cerr)?;
        let vnc_password = core::gen_vnc_password();
        let pid = self
            .host
            .launch(&hv, spec, &image_path, vnc_display, ssh_port, &vnc_password)
            .await
            .map_err(cerr)?;
        job.log(&format!(
            "qemu pid {pid} — vnc 127.0.0.1:{} ssh fwd 127.0.0.1:{}",
            5900 + vnc_display,
            ssh_port
        ))
        .await?;

        job.checkpoint("record").await?;
        let rec = VmRecord {
            spec: spec.clone(),
            vnc_display,
            ssh_port,
            vnc_password,
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
            image_sha256,
        };
        self.host.save_record(ctx, &rec).await.map_err(cerr)?;
        job.log("deployed — console via localvm.console or the Local VMs page")
            .await?;

        Ok(json!({
            "name": spec.name,
            "pid": pid,
            "vnc_port": rec.vnc_port(),
            "ssh_port": ssh_port,
        }))
    }
}
