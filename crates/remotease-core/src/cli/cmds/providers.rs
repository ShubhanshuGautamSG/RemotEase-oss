//! `remotease providers *` (linked cloud credentials + catalogs) and
//! `remotease market *` (plan search + provision/destroy) — the CLI
//! face of the Marketplace page.

use std::path::PathBuf;

use anyhow::Result;
use remotease_core::config::Config;
use serde_json::json;

use crate::cli::args::{MarketCommands, ProvidersCommands};
use crate::cli::out::Out;
use crate::cli::transport::Transport;
use crate::cli::{prompt, table};

pub async fn providers(config: &Config, out: &Out, command: ProvidersCommands) -> Result<()> {
    match command {
        ProvidersCommands::List => list(config, out).await,
        ProvidersCommands::Add {
            provider,
            token_file,
        } => add(config, out, &provider, token_file).await,
        ProvidersCommands::Remove { provider } => remove(config, out, &provider).await,
        ProvidersCommands::Sync { provider } => sync(config, out, provider).await,
        ProvidersCommands::Plans { provider } => plans(config, out, provider).await,
        ProvidersCommands::Check { provider } => check(config, out, &provider).await,
        ProvidersCommands::Status {
            provider,
            server_id,
        } => status(config, out, &provider, &server_id).await,
    }
}

async fn list(config: &Config, out: &Out) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let v = t.cap("provider.list", json!({})).await?;
    out.emit(&v, |o, v| {
        let rows: Vec<Vec<String>> = v
            .as_array()
            .map(|ps| {
                ps.iter()
                    .map(|p| {
                        let linked = p["linked"].as_bool().unwrap_or(false);
                        let check = p["token_check"].as_str();
                        vec![
                            p["id"].as_str().unwrap_or("").to_string(),
                            p["name"].as_str().unwrap_or("").to_string(),
                            match check {
                                Some("pending") => o.state_text("linked·unverified"),
                                Some("rejected") => o.state_text("linked·rejected"),
                                _ if linked => o.state_text("linked"),
                                _ => "not linked".to_string(),
                            },
                            p["regions"]
                                .as_array()
                                .map(Vec::len)
                                .unwrap_or(0)
                                .to_string(),
                        ]
                    })
                    .collect()
            })
            .unwrap_or_default();
        table::render_or_empty(
            o,
            &["ID", "PROVIDER", "STATE", "REGIONS"],
            rows,
            "no providers — `remotease providers add <id>` links one",
        );
    });
    Ok(())
}

/// Build Remotease's Oracle credential block from the OCI CLI's
/// `~/.oci/config` `[DEFAULT]` profile and the key file it points at.
fn oracle_from_oci_config() -> Result<String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("HOME is not set"))?;
    oracle_from_oci_config_at(&home)
}

fn oracle_from_oci_config_at(home: &std::path::Path) -> Result<String> {
    let cfg_path = home.join(".oci/config");
    let cfg = std::fs::read_to_string(&cfg_path).map_err(|_| {
        anyhow::anyhow!(
            "no {} — create an API key in the Oracle Console (profile → API keys → Add API key), \
             save the configuration preview and the private key into one file, then run \
             `remotease providers add oracle --token-file <file>` (or use the web UI)",
            cfg_path.display()
        )
    })?;
    let mut in_default = false;
    let (mut lines, mut key_file) = (Vec::new(), None);
    for line in cfg.lines().map(str::trim) {
        if line.starts_with('[') {
            in_default = line == "[DEFAULT]";
            continue;
        }
        if !in_default || line.is_empty() || line.starts_with('#') {
            continue;
        }
        match line.split_once('=') {
            Some((k, v)) if k.trim() == "key_file" => key_file = Some(v.trim().to_string()),
            Some(_) => lines.push(line.to_string()),
            None => {}
        }
    }
    let key_file = key_file
        .ok_or_else(|| anyhow::anyhow!("[DEFAULT] in {} has no key_file", cfg_path.display()))?;
    let key_path = match key_file.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(&key_file),
    };
    let key = std::fs::read_to_string(&key_path)
        .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", key_path.display()))?;
    Ok(format!("{}\n\n{}", lines.join("\n"), key.trim()))
}

/// `providers add` — the token goes through the hidden prompt or
/// `--token-file` into `secrets.put`; only its ref reaches the link
/// call. Env fallback (`REMOTEASE_<PROVIDER>_TOKEN`) keeps CI usable.
pub async fn add(
    config: &Config,
    out: &Out,
    provider: &str,
    token_file: Option<PathBuf>,
) -> Result<()> {
    let token = if let Some(path) = token_file {
        std::fs::read_to_string(&path)
            .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?
            .trim()
            .to_string()
    } else if let Ok(v) = std::env::var(format!(
        "REMOTEASE_{}_TOKEN",
        provider.to_uppercase().replace('-', "_")
    )) {
        v
    } else if provider == "oracle" {
        // Oracle signs requests with a key instead of a bearer token. If the
        // OCI CLI is already set up, reuse its config — no paste needed.
        oracle_from_oci_config()?
    } else {
        prompt::password(&format!("{provider} API token (sealed, never echoed)"))?
    };
    let t = Transport::resolve(config, out, out.local).await?;
    let v = t
        .cap(
            "provider.link",
            json!({ "provider": provider, "token": token }),
        )
        .await?;
    out.emit(&v, |o, v| {
        match v["token_check"].as_str().unwrap_or("pending") {
            "ok" => o.success(format!("{provider} linked — token verified")),
            "pending" => {
                o.success(format!("{provider} linked — token sealed"));
                o.hint(format!(
                    "could not reach {provider} to verify the token — \
                     it is saved as unverified and ops may fail until it can be checked"
                ));
            }
            _ => o.success(format!("{provider} linked — token sealed")),
        }
    });
    Ok(())
}

async fn remove(config: &Config, out: &Out, provider: &str) -> Result<()> {
    if !out.yes {
        let ok = if out.tty_in {
            prompt::confirm(
                &format!("Unlink {provider}? The stored token ref is dropped."),
                false,
            )?
        } else {
            anyhow::bail!("refusing to unlink {provider} without confirmation — pass -y")
        };
        if !ok {
            out.note("unchanged");
            return Ok(());
        }
    }
    let t = Transport::resolve(config, out, out.local).await?;
    let v = t
        .cap("provider.unlink", json!({ "provider": provider }))
        .await?;
    out.emit(&v, |o, _| o.success(format!("{provider} unlinked")));
    Ok(())
}

async fn sync(config: &Config, out: &Out, provider: Option<String>) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let spinner = out.spinner("syncing provider catalogs");
    let res = t
        .cap(
            "provider.sync",
            match provider {
                Some(p) => json!({ "provider": p }),
                None => json!({}),
            },
        )
        .await;
    spinner.finish_and_clear();
    let v = res?;
    out.emit(&v, |o, v| {
        let synced = v["synced"].as_i64().unwrap_or(0);
        let errors = v["errors"].as_array().map(Vec::len).unwrap_or(0);
        if errors == 0 {
            o.success(format!("synced {synced} provider server(s)"));
        } else {
            o.warn(format!("synced {synced} server(s), {errors} error(s)"));
            println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
        }
    });
    Ok(())
}

async fn plans(config: &Config, out: &Out, provider: Option<String>) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let v = t
        .cap(
            "provider.plans",
            match provider {
                Some(p) => json!({ "provider": p }),
                None => json!({}),
            },
        )
        .await?;
    out.emit(&v, |o, v| {
        let rows: Vec<Vec<String>> = v["plans"]
            .as_array()
            .map(|ps| ps.iter().map(|p| plan_row(p, o)).collect())
            .unwrap_or_default();
        table::render_or_empty(
            o,
            &["PROVIDER", "PLAN", "VCPU", "RAM", "DISK", "$/MO", "REGIONS"],
            rows,
            "no plans — link a provider first (`providers add`)",
        );
    });
    Ok(())
}

pub(crate) async fn check(config: &Config, out: &Out, provider: &str) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let v = t
        .cap("provider.preflight", json!({ "provider": provider }))
        .await?;
    out.emit(&v, |o, v| {
        for item in v["items"].as_array().into_iter().flatten() {
            let line = format!(
                "{} — {}",
                item["label"].as_str().unwrap_or(""),
                item["detail"].as_str().unwrap_or("")
            );
            if item["ok"] == true {
                o.success(line);
            } else {
                o.hint(format!("✗ {line}"));
            }
        }
    });
    if v["ok"] != true {
        anyhow::bail!("{provider} is not ready — see the items above");
    }
    Ok(())
}

async fn status(config: &Config, out: &Out, provider: &str, server_id: &str) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let v = t
        .cap(
            "provider.status",
            json!({ "provider": provider, "server_id": server_id }),
        )
        .await?;
    out.emit(&v, |o, v| {
        println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
        let _ = o;
    });
    Ok(())
}

/// One marketplace/provider plan row — fields differ per provider, so
/// read the common ones tolerantly.
fn plan_row(p: &serde_json::Value, o: &Out) -> Vec<String> {
    let _ = o;
    let num = |k: &str| {
        p[k].as_f64()
            .map(|n| {
                if n.fract() == 0.0 {
                    format!("{}", n as i64)
                } else {
                    format!("{n:.2}")
                }
            })
            .unwrap_or_else(|| "—".into())
    };
    vec![
        p["provider"].as_str().unwrap_or("—").to_string(),
        p["plan_id"]
            .as_str()
            .or_else(|| p["id"].as_str())
            .unwrap_or("—")
            .to_string(),
        num("vcpus"),
        p["memory_mb"]
            .as_u64()
            .map(|m| format!("{}G", m / 1024))
            .unwrap_or_else(|| "—".into()),
        format!("{}G", num("disk_gb")),
        num("monthly_price_usd"),
        p["regions"]
            .as_array()
            .map(|r| r.len().to_string())
            .unwrap_or_else(|| "—".into()),
    ]
}

pub async fn market(config: &Config, out: &Out, command: MarketCommands) -> Result<()> {
    match command {
        MarketCommands::Search {
            provider,
            region,
            max_vcpus,
            max_price,
        } => search(config, out, provider, region, max_vcpus, max_price).await,
        MarketCommands::Provision {
            provider,
            plan,
            region,
            name,
        } => provision(config, out, provider, plan, region, name).await,
        MarketCommands::Destroy {
            provider,
            server_id,
        } => destroy(config, out, &provider, &server_id).await,
        MarketCommands::Wait {
            provider,
            server_id,
            timeout_secs,
        } => wait(config, out, &provider, &server_id, timeout_secs).await,
    }
}

async fn search(
    config: &Config,
    out: &Out,
    provider: Option<String>,
    region: Option<String>,
    max_vcpus: Option<u32>,
    max_price: Option<f64>,
) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let mut input = json!({});
    if let Some(p) = provider {
        input["provider"] = json!(p);
    }
    if let Some(r) = region {
        input["region"] = json!(r);
    }
    let mut v = t.cap("market.search", input).await?;
    // Client-side filters — the cap takes provider/region; price+vcpu
    // narrow the listing here.
    if let (Some(arr), Some(max)) = (v["plans"].as_array().cloned(), max_vcpus) {
        v["plans"] = json!(
            arr.into_iter()
                .filter(|p| p["vcpus"].as_u64().unwrap_or(0) <= max as u64)
                .collect::<Vec<_>>()
        );
    }
    if let (Some(arr), Some(max)) = (v["plans"].as_array().cloned(), max_price) {
        v["plans"] = json!(
            arr.into_iter()
                .filter(|p| p["monthly_price_usd"].as_f64().unwrap_or(f64::MAX) <= max)
                .collect::<Vec<_>>()
        );
    }
    out.emit(&v, |o, v| {
        let rows: Vec<Vec<String>> = v["plans"]
            .as_array()
            .map(|ps| ps.iter().map(|p| plan_row(p, o)).collect())
            .unwrap_or_default();
        table::render_or_empty(
            o,
            &["PROVIDER", "PLAN", "VCPU", "RAM", "DISK", "$/MO", "REGIONS"],
            rows,
            "no plans match — check `providers list` for linked providers",
        );
    });
    Ok(())
}

/// `market provision` — flags or the picker wizard; submits
/// `market.provision` and takes the job through the watch/approve flow.
pub(crate) async fn provision(
    config: &Config,
    out: &Out,
    provider: Option<String>,
    plan: Option<String>,
    region: Option<String>,
    name: Option<String>,
) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;

    // Missing pieces come from `market search` + pickers on a TTY.
    let (provider, plan, region) = match (provider, plan, region) {
        (Some(p), Some(pl), Some(r)) => (p, pl, r),
        (provider, plan, region) if out.tty_in => {
            // Pull the catalog once and drive a provider → plan → region
            // picker chain.
            let v = t.cap("market.search", json!({})).await?;
            let provider = match provider {
                Some(p) => p,
                None => {
                    let mut ids: Vec<String> = v["plans"]
                        .as_array()
                        .map(|ps| {
                            let mut seen = Vec::new();
                            for p in ps {
                                let id = p["provider"].as_str().unwrap_or_default().to_string();
                                if !seen.contains(&id) {
                                    seen.push(id);
                                }
                            }
                            seen
                        })
                        .unwrap_or_default();
                    ids.sort();
                    ids[prompt::select("Provider", &ids)?].clone()
                }
            };
            let plan = match plan {
                Some(p) => p,
                None => {
                    let entries: Vec<&serde_json::Value> = v["plans"]
                        .as_array()
                        .map(|ps| {
                            ps.iter()
                                .filter(|p| p["provider"].as_str() == Some(provider.as_str()))
                                .collect()
                        })
                        .unwrap_or_default();
                    let labels: Vec<String> = entries
                        .iter()
                        .map(|p| plan_row(p, out).join("  "))
                        .collect();
                    let idx = prompt::select("Plan", &labels)?;
                    let p = entries[idx];
                    p["plan_id"]
                        .as_str()
                        .or_else(|| p["id"].as_str())
                        .unwrap_or_default()
                        .to_string()
                }
            };
            let region = match region {
                Some(r) => r,
                None => {
                    let plan_entry = v["plans"]
                        .as_array()
                        .and_then(|ps| {
                            ps.iter().find(|p| {
                                p["provider"].as_str() == Some(provider.as_str())
                                    && (p["plan_id"].as_str() == Some(plan.as_str())
                                        || p["id"].as_str() == Some(plan.as_str()))
                            })
                        })
                        .cloned()
                        .unwrap_or(json!({}));
                    let regions: Vec<String> = plan_entry["regions"]
                        .as_array()
                        .map(|rs| {
                            rs.iter()
                                .filter_map(|r| r.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    if regions.is_empty() {
                        prompt::input("Region", Some("fra1"))?
                    } else {
                        regions[prompt::select("Region", &regions)?].clone()
                    }
                }
            };
            (provider, plan, region)
        }
        _ => anyhow::bail!(
            "non-interactive: pass --provider, --plan, and --region \
             (browse with `remotease market search`)"
        ),
    };

    let name = match name {
        Some(n) => n,
        None if out.tty_in => prompt::input("Name for the server", None)?,
        None => anyhow::bail!("non-interactive: pass --name"),
    };

    let v = crate::cli::submit_job(
        &t,
        out,
        "market.provision",
        json!({
            "provider": provider,
            "plan_id": plan,
            "region": region,
            "name": name,
        }),
        "market.provision",
    )
    .await?;
    out.emit(&v, |o, v| {
        o.success(format!("provisioned {name}"));
        println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
    });
    Ok(())
}

async fn destroy(config: &Config, out: &Out, provider: &str, server_id: &str) -> Result<()> {
    if !out.yes {
        let ok = if out.tty_in {
            prompt::confirm(
                &format!("Destroy {provider}/{server_id}? This is irreversible."),
                false,
            )?
        } else {
            anyhow::bail!("refusing to destroy {provider}/{server_id} without -y")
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
        "market.destroy",
        json!({ "provider": provider, "server_id": server_id }),
        "market.destroy",
    )
    .await?;
    out.emit(&v, |o, _| o.success(format!("destroyed {server_id}")));
    Ok(())
}

async fn wait(
    config: &Config,
    out: &Out,
    provider: &str,
    server_id: &str,
    timeout_secs: Option<u64>,
) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let mut input = json!({ "provider": provider, "server_id": server_id });
    if let Some(s) = timeout_secs {
        input["timeout_secs"] = json!(s);
    }
    let spinner = out.spinner(format!("waiting for {provider}/{server_id}"));
    let res = t.cap("provider.wait", input).await;
    spinner.finish_and_clear();
    let v = res?;
    out.emit(&v, |o, v| {
        o.success(format!(
            "{}/{} → {}",
            provider,
            server_id,
            v["status"].as_str().unwrap_or("ready")
        ));
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_the_credential_block_from_the_oci_cli_profile() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".oci")).unwrap();
        std::fs::write(
            home.path().join(".oci/config"),
            "[OTHER]\nuser=ocid1.user.oc1..other\n\n[DEFAULT]\nuser=ocid1.user.oc1..me\n\
             fingerprint=aa:bb\ntenancy=ocid1.tenancy.oc1..t\nregion=us-ashburn-1\n\
             key_file=~/.oci/key.pem\n",
        )
        .unwrap();
        std::fs::write(
            home.path().join(".oci/key.pem"),
            "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n",
        )
        .unwrap();
        let block = oracle_from_oci_config_at(home.path()).unwrap();
        assert!(block.contains("user=ocid1.user.oc1..me"), "{block}");
        assert!(!block.contains("other"), "only the DEFAULT profile is used");
        assert!(
            !block.contains("key_file"),
            "the path is replaced by the key itself"
        );
        assert!(block.contains("BEGIN PRIVATE KEY"));
    }

    #[test]
    fn explains_what_to_do_without_an_oci_config() {
        let home = tempfile::tempdir().unwrap();
        let err = oracle_from_oci_config_at(home.path())
            .unwrap_err()
            .to_string();
        assert!(err.contains("--token-file"), "{err}");
    }
}
