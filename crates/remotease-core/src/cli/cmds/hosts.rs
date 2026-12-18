//! `remotease hosts *` plus the `ssh`/`exec` top-level aliases — the
//! CLI face of the Inventory page.

use anyhow::Result;
use remotease_core::config::Config;
use serde_json::json;

use crate::cli::args::HostsCommands;
use crate::cli::out::{Mode, Out, kv_block, plain_connection_error};
use crate::cli::transport::Transport;
use crate::cli::{prompt, table, theme};

pub async fn hosts(config: &Config, out: &Out, command: HostsCommands) -> Result<()> {
    match command {
        HostsCommands::List => list(config, out).await,
        HostsCommands::Show { vps } => show(config, out, &vps).await,
        HostsCommands::Import {
            ip,
            ssh_port,
            name,
            password,
            key_file,
            key_passphrase,
            user,
        } => {
            let opts = ImportOpts {
                ip,
                ssh_port,
                name,
                password,
                key_file,
                key_passphrase,
                user,
            };
            import(config, out, opts).await
        }
        HostsCommands::Probe { vps } => probe(config, out, &vps).await,
        HostsCommands::Harden { vps, dry_run } => harden(config, out, &vps, dry_run).await,
        HostsCommands::Profile { vps, alias } => profile(config, out, &vps, alias).await,
        HostsCommands::Exec { vps, cmd } => exec(config, out, &vps, &cmd).await,
        HostsCommands::SetStatus { vps, status } => set_status(config, out, &vps, &status).await,
    }
}

async fn list(config: &Config, out: &Out) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let v = t.cap("vps.list", json!({})).await?;
    out.emit(&v, |o, v| {
        let rows: Vec<Vec<String>> = v["vps"]
            .as_array()
            .map(|hs| {
                hs.iter()
                    .map(|h| {
                        let status = h["status"].as_str().unwrap_or("unknown");
                        let glyph = theme::host_status_glyph(status);
                        vec![
                            h["id"].to_string(),
                            h["name"].as_str().unwrap_or("").to_string(),
                            format!(
                                "{}:{}",
                                h["ip"].as_str().unwrap_or(""),
                                h["ssh_port"].as_u64().unwrap_or(22)
                            ),
                            h["ssh_user"].as_str().unwrap_or("").to_string(),
                            h["provider"].as_str().unwrap_or("—").to_string(),
                            format!("{} {}", glyph, o.state_text(status)),
                        ]
                    })
                    .collect()
            })
            .unwrap_or_default();
        table::render_or_empty(
            o,
            &["ID", "NAME", "ADDRESS", "USER", "PROVIDER", "STATUS"],
            rows,
            "no hosts yet — `remotease hosts import` adds one, or `remotease market provision` creates it",
        );
    });
    Ok(())
}

async fn show(config: &Config, out: &Out, vps: &str) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let id = crate::cli::resolve_vps(&t, vps).await?;
    let v = t.cap("inventory.vps.get", json!({ "id": id })).await?;
    out.emit(&v, |o, v| {
        let fields: Vec<(&str, String)> = [
            ("id", v["id"].to_string()),
            ("name", v["name"].as_str().unwrap_or("—").to_string()),
            ("ip", v["ip"].as_str().unwrap_or("—").to_string()),
            ("ssh port", v["ssh_port"].to_string()),
            (
                "ssh user",
                v["ssh_user"].as_str().unwrap_or("—").to_string(),
            ),
            ("status", v["status"].as_str().unwrap_or("—").to_string()),
            (
                "provider",
                v["provider"].as_str().unwrap_or("—").to_string(),
            ),
            (
                "external id",
                v["external_id"].as_str().unwrap_or("—").to_string(),
            ),
            (
                "host key fp",
                v["host_key_fp"].as_str().unwrap_or("—").to_string(),
            ),
            ("key ref", v["key_ref"].as_str().unwrap_or("—").to_string()),
            (
                "password ref",
                v["password_ref"].as_str().unwrap_or("—").to_string(),
            ),
        ]
        .into_iter()
        .collect();
        println!("{}", kv_block(o, &fields));
    });
    Ok(())
}

/// `hosts import` — flags or a wizard walk: ip → name → port → hidden
/// password prompt → `vps.import` (which seals it and probes). Offers
/// hardening next.
/// A `hosts import` already resolved down to the key-login path — every
/// field [`import`] has by the time it calls [`import_with_key`].
struct KeyImport {
    ip: String,
    port: u16,
    name: Option<String>,
    key_file: std::path::PathBuf,
    key_passphrase: Option<String>,
    user: Option<String>,
}

/// Import a box that only accepts key login (any cloud-generated key, a
/// non-root user): seal the key, add the row, then probe. The private key
/// goes straight into the secrets store; only its ref is stored.
async fn import_with_key(config: &Config, out: &Out, opts: KeyImport) -> Result<()> {
    let KeyImport {
        ip,
        port,
        name,
        key_file,
        key_passphrase,
        user,
    } = opts;
    let key = std::fs::read_to_string(&key_file)
        .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", key_file.display()))?;
    if !key.contains("PRIVATE KEY") {
        anyhow::bail!("{} does not look like a private key", key_file.display());
    }
    // `secrets.put`'s passphrase unlock only decodes OpenSSH-format keys
    // (russh's `PrivateKey::from_openssh`) — a legacy PEM/PKCS8 encrypted
    // key would pass this same "ENCRYPTED" sniff below, prompt for a
    // passphrase, then fail inside the capability with a confusing "not
    // a valid OpenSSH private key". Reject it here instead, before the
    // prompt, with a hint the user can act on.
    if is_legacy_encrypted_pem(&key) {
        anyhow::bail!(
            "{} is an encrypted PEM/PKCS8 key — only encrypted OpenSSH keys \
             support passphrase import. Re-export it in OpenSSH format \
             (`ssh-keygen -p -f {}`) and re-import.",
            key_file.display(),
            key_file.display()
        );
    }
    // Old PEM keys say ENCRYPTED; new OpenSSH keys don't, so a wrong guess
    // surfaces as the capability's "not passphrase-protected" error.
    let passphrase = match key_passphrase {
        Some(p) => Some(p),
        None if key.contains("ENCRYPTED") || key_is_openssh_encrypted(&key) => Some(
            prompt::password("Key passphrase (used once to unlock the key)")?,
        ),
        None => None,
    };
    let user = user.unwrap_or_else(|| "root".to_string());
    let t = Transport::resolve(config, out, out.local).await?;
    out.step(format!("importing {user}@{ip} with a key…"));
    let mut put_input = json!({ "kind": "key", "value": key });
    if let Some(p) = passphrase {
        put_input["passphrase"] = json!(p);
    }
    let put = t.cap("secrets.put", put_input).await?;
    let key_ref = put["ref"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("secrets.put reply missing ref"))?
        .to_string();
    let row = match retry_row(&t, &ip, port).await? {
        Some(existing) => {
            let id = existing["id"].as_i64().unwrap_or_default();
            t.cap(
                "inventory.vps.set_credentials",
                json!({ "id": id, "ssh_user": user, "key_ref": key_ref, "password_ref": null }),
            )
            .await?;
            existing
        }
        None => {
            t.cap(
                "inventory.vps.add",
                json!({
                    "name": name.unwrap_or_else(|| ip.clone()),
                    "provider": null,
                    "ip": ip,
                    "ssh_port": port,
                    "ssh_user": user,
                    "key_ref": key_ref,
                }),
            )
            .await?
        }
    };
    let id = row["id"].as_i64().unwrap_or_default();
    let display = row["name"].as_str().unwrap_or(&ip).to_string();
    match t.cap("vps.probe", json!({ "vps_id": id })).await {
        Ok(_) => out.emit(&row, |o, _| {
            o.success(format!(
                "imported {display} as host #{id} — key sealed, host key pinned"
            ))
        }),
        Err(e) => {
            out.emit(&row, |o, _| {
                o.success(format!("imported {display} as host #{id} — key sealed"))
            });
            let (why, cause) = plain_connection_error(&e.to_string());
            let hint = cause.unwrap_or(
                "Check the user, port and that this is the key the box was created with.",
            );
            anyhow::bail!("saved, but could not connect as {user}@{ip}:{port}: {why}\n{hint}");
        }
    }
    Ok(())
}

/// A box already saved at this address. An unreachable one is returned so the
/// import updates it instead of adding a duplicate; a working one is an error.
async fn retry_row(t: &Transport, ip: &str, port: u16) -> Result<Option<serde_json::Value>> {
    let list = t.cap("vps.list", json!({})).await?;
    let same = list["vps"].as_array().into_iter().flatten().filter(|v| {
        v["ip"].as_str() == Some(ip)
            && v["ssh_port"].as_u64() == Some(u64::from(port))
            && v["status"].as_str() != Some("destroyed")
    });
    let mut retry = None;
    for v in same {
        if v["status"].as_str() == Some("unreachable") {
            retry = Some(v.clone());
        } else {
            anyhow::bail!(
                "{ip}:{port} is already in your inventory as {} (host #{}); see `remotease hosts show {}`",
                v["name"].as_str().unwrap_or(ip),
                v["id"],
                v["id"]
            );
        }
    }
    Ok(retry)
}

/// True for a new-format OpenSSH key whose cipher isn't "none": the body
/// is `openssh-key-v1\0` then a length-prefixed cipher name.
fn key_is_openssh_encrypted(pem: &str) -> bool {
    use base64::Engine as _;
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(body.trim()) else {
        return false;
    };
    let magic = b"openssh-key-v1\0";
    let Some(rest) = raw.strip_prefix(magic.as_slice()) else {
        return false;
    };
    let Some((len, rest)) = rest.split_first_chunk::<4>() else {
        return false;
    };
    let len = u32::from_be_bytes(*len) as usize;
    rest.get(..len).is_some_and(|c| c != b"none")
}

/// True for a classic OpenSSL PEM (`Proc-Type: 4,ENCRYPTED`) or PKCS8
/// (`BEGIN ENCRYPTED PRIVATE KEY`) encrypted key — formats
/// `unlock_key`'s OpenSSH-only decoder cannot unlock. An OpenSSH key
/// never contains the literal word `ENCRYPTED` (its cipher name is
/// inside the base64 body, sniffed separately by
/// [`key_is_openssh_encrypted`]), so this check can't misfire on one.
fn is_legacy_encrypted_pem(pem: &str) -> bool {
    pem.contains("ENCRYPTED") && !pem.contains("OPENSSH PRIVATE KEY")
}

#[cfg(test)]
mod key_format_tests {
    use super::{is_legacy_encrypted_pem, key_is_openssh_encrypted};

    #[test]
    fn legacy_pem_proc_type_header_is_detected() {
        let pem = "-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,0\n\nabc\n-----END RSA PRIVATE KEY-----\n";
        assert!(is_legacy_encrypted_pem(pem));
    }

    #[test]
    fn legacy_pkcs8_header_is_detected() {
        let pem =
            "-----BEGIN ENCRYPTED PRIVATE KEY-----\nabc\n-----END ENCRYPTED PRIVATE KEY-----\n";
        assert!(is_legacy_encrypted_pem(pem));
    }

    #[test]
    fn openssh_key_is_never_flagged_as_legacy() {
        let pem = "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----\n";
        assert!(!is_legacy_encrypted_pem(pem));
        // Not valid base64/openssh-key-v1 body, but must not panic.
        assert!(!key_is_openssh_encrypted(pem));
    }

    #[test]
    fn unencrypted_pem_is_not_flagged() {
        let pem = "-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----\n";
        assert!(!is_legacy_encrypted_pem(pem));
    }
}

/// What `hosts import` was asked to do; anything left `None` is prompted
/// for (on a terminal) or defaulted.
#[derive(Default)]
pub struct ImportOpts {
    pub ip: Option<String>,
    pub ssh_port: Option<u16>,
    pub name: Option<String>,
    pub password: Option<String>,
    pub key_file: Option<std::path::PathBuf>,
    pub key_passphrase: Option<String>,
    pub user: Option<String>,
}

pub async fn import(config: &Config, out: &Out, opts: ImportOpts) -> Result<()> {
    let ImportOpts {
        ip,
        ssh_port,
        name,
        password,
        key_file,
        key_passphrase,
        user,
    } = opts;
    let ip = match ip {
        Some(ip) => ip,
        None => prompt::input("Host IP address", None)?,
    };
    ip.parse::<std::net::IpAddr>()
        .map_err(|_| anyhow::anyhow!("{ip:?} is not a valid IP address"))?;
    let name = match name {
        Some(n) => Some(n),
        None if out.tty_in => {
            let n = prompt::input("Name for this host", Some(&ip))?;
            Some(if n.is_empty() { ip.clone() } else { n })
        }
        None => None,
    };
    if ssh_port == Some(0) {
        anyhow::bail!("SSH port must be a number from 1 to 65535");
    }
    let port = match ssh_port {
        Some(p) => p,
        None if out.tty_in => {
            let p = prompt::input("SSH port", Some("22"))?;
            match p.parse::<u16>() {
                Ok(n) if n >= 1 => n,
                _ => anyhow::bail!("{p:?} is not a valid port (use a number from 1 to 65535)"),
            }
        }
        None => 22,
    };
    if let Some(path) = key_file {
        return import_with_key(
            config,
            out,
            KeyImport {
                ip,
                port,
                name,
                key_file: path,
                key_passphrase,
                user,
            },
        )
        .await;
    }
    let password = match password {
        Some(p) => p,
        None => prompt::password("Root password (sealed into the secrets store)")?,
    };

    let t = Transport::resolve(config, out, out.local).await?;
    out.step(format!("importing {ip}…"));
    let v = if let Some(existing) = retry_row(&t, &ip, port).await? {
        // The same address failed before: update that entry, no duplicate.
        let id = existing["id"].as_i64().unwrap_or_default();
        let put = t
            .cap(
                "secrets.put",
                json!({ "kind": "password", "value": password }),
            )
            .await?;
        t.cap(
            "inventory.vps.set_credentials",
            json!({ "id": id, "ssh_user": "root", "key_ref": null, "password_ref": put["ref"] }),
        )
        .await?;
        t.cap("vps.probe", json!({ "vps_id": id })).await?;
        json!({ "vps": existing })
    } else {
        let mut input = json!({ "ip": ip, "root_password": password, "ssh_port": port });
        if let Some(n) = name {
            input["name"] = json!(n);
        }
        t.cap("vps.import", input).await.map_err(|e| {
            let raw = e.to_string();
            if raw.contains("recorded but unreachable") {
                let (why, _) = plain_connection_error(&raw);
                anyhow::anyhow!(
                    "saved, but could not connect as root@{ip}:{port}: {why}\nRun the import again with the right password to update that entry (no duplicate is added)."
                )
            } else {
                e
            }
        })?
    };
    let id = v["vps"]["id"].as_i64().unwrap_or_default();
    let display = v["vps"]["name"].as_str().unwrap_or(&ip).to_string();
    out.emit(&v, |o, _| {
        o.success(format!(
            "imported {display} as host #{id} — password sealed, key pinned"
        ));
    });
    // Harden is the obvious next step — offer it on a TTY.
    let go = if out.yes {
        false // -y doesn't mean "also harden"; it means don't ask.
    } else if out.tty_in {
        prompt::confirm("Harden it now (ssh user + key auth, password off)?", true)?
    } else {
        false
    };
    if go {
        harden(config, out, &id.to_string(), false).await?;
    } else if !out.quiet {
        out.hint(format!("harden it with `remotease hosts harden {id}`"));
    }
    Ok(())
}

async fn probe(config: &Config, out: &Out, vps: &str) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let id = crate::cli::resolve_vps(&t, vps).await?;
    let spinner = out.spinner(format!("probing {vps}"));
    let res = t.cap("vps.probe", json!({ "vps_id": id })).await;
    spinner.finish_and_clear();
    let v = res?;
    out.emit(&v, |o, v| {
        let reachable = v["reachable"].as_bool().unwrap_or(false);
        let fields: Vec<(&str, String)> = vec![
            (
                "reachable",
                o.state_text(if reachable { "yes" } else { "no" }),
            ),
            ("os", v["os"].as_str().unwrap_or("—").to_string()),
            ("ssh", v["ssh_banner"].as_str().unwrap_or("—").to_string()),
        ];
        println!("{}", kv_block(o, &fields));
    });
    Ok(())
}

async fn harden(config: &Config, out: &Out, vps: &str, dry_run: bool) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let id = crate::cli::resolve_vps(&t, vps).await?;
    if dry_run {
        let v = t
            .cap("vps.harden", json!({ "vps_id": id, "dry_run": true }))
            .await?;
        out.emit(&v, |o, v| {
            println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
            let _ = o;
        });
        return Ok(());
    }
    out.warn("hardening disables root password login — make sure key auth works");
    let v = crate::cli::submit_job(&t, out, "vps.harden", json!({ "vps_id": id }), "vps.harden")
        .await?;
    out.emit(&v, |o, _| o.success("hardened"));
    Ok(())
}

async fn profile(config: &Config, out: &Out, vps: &str, alias: Option<String>) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let id = crate::cli::resolve_vps(&t, vps).await?;
    let mut input = json!({ "vps_id": id });
    if let Some(a) = alias {
        input["alias"] = json!(a);
    }
    let v = t.cap("vps.profile.write", input).await?;
    out.emit(&v, |o, v| {
        let alias = v["alias"].as_str().unwrap_or(vps).to_string();
        o.success(format!("ssh profile written — `ssh {alias}` works"));
        let fields: Vec<(&str, String)> = vec![
            ("alias", alias),
            ("config", v["path"].as_str().unwrap_or("").to_string()),
        ];
        println!("{}", kv_block(o, &fields));
    });
    Ok(())
}

/// `remotease exec <vps> <cmd…>` — `ssh.exec` over the platform's SSH
/// layer. stdout/stderr stream through; the exit code propagates.
pub async fn exec(config: &Config, out: &Out, vps: &str, cmd: &[String]) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let id = crate::cli::resolve_vps(&t, vps).await?;
    let command = cmd.join(" ");
    let v = t
        .cap("ssh.exec", json!({ "vps_id": id, "cmd": command }))
        .await?;
    // Data contract: stdout of the remote command is *the* output — it
    // goes to stdout even in table mode so pipes see the real bytes.
    if matches!(out.mode, Mode::Json | Mode::Yaml) {
        out.emit(&v, |_, _| {});
        return Ok(());
    }
    if let Some(stdout) = v["stdout"].as_str() {
        print!("{stdout}");
    }
    if let Some(stderr) = v["stderr"].as_str()
        && !stderr.is_empty()
    {
        eprint!("{stderr}");
    }
    let code = v["exit_code"].as_i64().unwrap_or(0);
    if code != 0 {
        std::process::exit(code as i32);
    }
    Ok(())
}

/// `remotease ssh <vps>` — write the platform ssh profile then hand the
/// terminal to the system client. No local ssh → point at `shell --vps`.
pub async fn ssh(config: &Config, out: &Out, vps: &str, extra: Vec<String>) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let id = crate::cli::resolve_vps(&t, vps).await?;
    let v = t.cap("vps.profile.write", json!({ "vps_id": id })).await?;
    let alias = v["alias"].as_str().unwrap_or(vps).to_string();
    let ssh_prog = std::env::var("SSH").unwrap_or_else(|_| "ssh".to_string());
    out.note(format!(
        "connecting as {alias} (profile under ~/.ssh/config.d/)"
    ));
    let status = std::process::Command::new(&ssh_prog)
        .arg(&alias)
        .args(&extra)
        .status();
    match status {
        Ok(s) => {
            if let Some(code) = s.code()
                && code != 0
            {
                std::process::exit(code);
            }
            Ok(())
        }
        Err(e) => anyhow::bail!(
            "couldn't start {ssh_prog}: {e} — install an ssh client or use \
             `remotease shell --vps {id}` which stays inside the platform"
        ),
    }
}

async fn set_status(config: &Config, out: &Out, vps: &str, status: &str) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let id = crate::cli::resolve_vps(&t, vps).await?;
    let v = t
        .cap(
            "inventory.vps.set_status",
            json!({ "id": id, "status": status }),
        )
        .await?;
    out.emit(&v, |o, v| {
        o.success(format!(
            "{} → {}",
            v["name"].as_str().unwrap_or(vps),
            v["status"].as_str().unwrap_or(status)
        ));
    });
    Ok(())
}
