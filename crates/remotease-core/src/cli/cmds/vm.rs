//! `remotease vm *` — local QEMU/libvirt VMs; the CLI face of the
//! Local VMs page. `vm console` prints the VNC endpoint rather than
//! trying to draw a framebuffer in the terminal.

use anyhow::Result;
use remotease_core::config::Config;
use serde_json::json;

use crate::cli::args::VmCommands;
use crate::cli::out::{Out, kv_block};
use crate::cli::transport::Transport;
use crate::cli::{prompt, table};

pub async fn vm(config: &Config, out: &Out, command: VmCommands) -> Result<()> {
    match command {
        VmCommands::List => list(config, out).await,
        VmCommands::Detect => detect(config, out).await,
        VmCommands::Deploy {
            name,
            cpus,
            memory_mb,
            disk_gb,
            image_url,
            image_sha256,
            image_kind,
        } => {
            deploy(
                config,
                out,
                name,
                cpus,
                memory_mb,
                disk_gb,
                image_url,
                image_sha256,
                image_kind,
            )
            .await
        }
        VmCommands::Start { name } => control(config, out, &name, "localvm.start").await,
        VmCommands::Stop { name, force } => stop(config, out, &name, force).await,
        VmCommands::Status { name } => status(config, out, &name).await,
        VmCommands::Destroy { name } => destroy(config, out, &name).await,
        VmCommands::Console { name } => console(config, out, &name).await,
    }
}

async fn list(config: &Config, out: &Out) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let v = t.cap("localvm.list", json!({})).await?;
    out.emit(&v, |o, v| {
        let rows: Vec<Vec<String>> = v["vms"]
            .as_array()
            .map(|vs| {
                vs.iter()
                    .map(|vm| {
                        let st = vm["state"].as_str().unwrap_or("unknown");
                        vec![
                            vm["name"].as_str().unwrap_or("").to_string(),
                            o.state_text(st),
                            vm["cpus"].to_string(),
                            format!("{}M", vm["memory_mb"]),
                            format!("{}G", vm["disk_gb"]),
                            vm["ssh_port"].to_string(),
                        ]
                    })
                    .collect()
            })
            .unwrap_or_default();
        table::render_or_empty(
            o,
            &["NAME", "STATE", "CPU", "RAM", "DISK", "SSH PORT"],
            rows,
            "no local VMs — `remotease vm deploy` creates one",
        );
    });
    Ok(())
}

async fn detect(config: &Config, out: &Out) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let v = t.cap("localvm.detect", json!({})).await?;
    out.emit(&v, |o, v| {
        let available = v["available"].as_bool().unwrap_or(false);
        let rows: Vec<(&str, String)> = vec![
            (
                "available",
                o.state_text(if available { "yes" } else { "no" }),
            ),
            ("backend", v["backend"].as_str().unwrap_or("—").to_string()),
            (
                "acceleration",
                v["acceleration"].as_str().unwrap_or("—").to_string(),
            ),
        ];
        println!("{}", kv_block(o, &rows));
        if !available && let Some(reason) = v["reason"].as_str() {
            o.hint(reason);
        }
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn deploy(
    config: &Config,
    out: &Out,
    name: Option<String>,
    cpus: Option<u32>,
    memory_mb: Option<u32>,
    disk_gb: Option<u32>,
    image_url: Option<String>,
    image_sha256: Option<String>,
    image_kind: Option<String>,
) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let name = match name {
        Some(n) => n,
        None if out.tty_in => prompt::input("VM name", Some("dev1"))?,
        None => "dev1".to_string(),
    };
    let mut input = json!({ "name": name });
    if let Some(c) = cpus {
        input["cpus"] = json!(c);
    }
    if let Some(m) = memory_mb {
        input["memory_mb"] = json!(m);
    }
    if let Some(d) = disk_gb {
        input["disk_gb"] = json!(d);
    }
    if let Some(u) = image_url {
        input["image_url"] = json!(u);
    }
    if let Some(s) = image_sha256 {
        input["image_sha256"] = json!(s);
    }
    if let Some(k) = image_kind {
        input["image_kind"] = json!(k);
    }
    let v = crate::cli::submit_job(&t, out, "localvm.deploy", input, "localvm.deploy").await?;
    out.emit(&v, |o, _| o.success(format!("deployed {name}")));
    Ok(())
}

async fn control(config: &Config, out: &Out, name: &str, cap: &str) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let v = t.cap(cap, json!({ "name": name })).await?;
    out.emit(&v, |o, _| o.success(format!("{name}: done")));
    Ok(())
}

async fn stop(config: &Config, out: &Out, name: &str, force: bool) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let v = t
        .cap("localvm.stop", json!({ "name": name, "force": force }))
        .await?;
    out.emit(&v, |o, _| o.success(format!("{name} stopped")));
    Ok(())
}

async fn status(config: &Config, out: &Out, name: &str) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let v = t.cap("localvm.status", json!({ "name": name })).await?;
    out.emit(&v, |o, v| {
        let rows: Vec<(&str, String)> = vec![
            ("name", v["name"].as_str().unwrap_or(name).to_string()),
            (
                "state",
                o.state_text(v["state"].as_str().unwrap_or("unknown")),
            ),
            ("ssh port", v["ssh_port"].to_string()),
            ("vnc", v["vnc_display"].as_str().unwrap_or("—").to_string()),
        ];
        println!("{}", kv_block(o, &rows));
    });
    Ok(())
}

async fn destroy(config: &Config, out: &Out, name: &str) -> Result<()> {
    if !out.yes {
        let ok = if out.tty_in {
            prompt::confirm(&format!("Destroy VM {name}? Its disk is deleted."), false)?
        } else {
            anyhow::bail!("refusing to destroy VM {name} without -y")
        };
        if !ok {
            out.note("unchanged");
            return Ok(());
        }
    }
    let t = Transport::resolve(config, out, out.local).await?;
    let v = crate::cli::submit_job(
        &t,
        out,
        "localvm.destroy",
        json!({ "name": name }),
        "localvm.destroy",
    )
    .await?;
    out.emit(&v, |o, _| o.success(format!("destroyed {name}")));
    Ok(())
}

async fn console(config: &Config, out: &Out, name: &str) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let v = t.cap("localvm.console", json!({ "name": name })).await?;
    out.emit(&v, |o, v| {
        let rows: Vec<(&str, String)> = vec![
            (
                "vnc host",
                v["vnc_host"].as_str().unwrap_or("—").to_string(),
            ),
            ("vnc port", v["vnc_port"].to_string()),
            ("url", v["vnc_url"].as_str().unwrap_or("—").to_string()),
        ];
        println!("{}", kv_block(o, &rows));
        o.hint("VNC isn't rendered in a terminal — point a viewer at that endpoint");
    });
    Ok(())
}
