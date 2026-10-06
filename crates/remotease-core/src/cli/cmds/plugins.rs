//! `remotease plugins *` — the Plugins page's CLI face. Local-dir
//! commands (list/keygen/sign/trust/local-path install) open the
//! inventory directly; catalog commands (search/outdated/id-install/
//! update/consent/revoke) go through the running serve's loopback API
//! so jobs land in the server's durable runner.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use remotease_core::config::Config;
use remotease_inventory::Inventory;
use serde_json::{Value, json};

use crate::cli::args::{PluginsCommands, TrustCommands};
use crate::cli::out::{Mode, Out};
use crate::cli::transport::Transport;
use crate::cli::{prompt, table};

pub async fn plugins(config: Config, out: &Out, command: PluginsCommands) -> Result<()> {
    match &command {
        PluginsCommands::Search { query } => {
            return plugins_search(config, out, query.as_deref()).await;
        }
        PluginsCommands::Outdated => return plugins_outdated(config, out).await,
        PluginsCommands::Update { plugin_id } => {
            return plugins_registry_stage(&config, out, "plugin.update", plugin_id, "updated")
                .await;
        }
        PluginsCommands::Consent { plugin_id } => {
            return plugins_consent(&config, out, plugin_id).await;
        }
        PluginsCommands::Revoke { plugin_id } => {
            return plugins_revoke(&config, out, plugin_id).await;
        }
        PluginsCommands::Install { target }
            if !Path::new(target).exists() && !looks_like_path(target) =>
        {
            return plugins_registry_stage(&config, out, "plugin.install", target, "installed")
                .await;
        }
        _ => {}
    }

    let plugins_dir = config.data_dir.join("plugins");
    let inventory = Inventory::open(&config.data_dir.join("remotease.db"))
        .await
        .context("opening inventory database")?;
    let consents = inventory.plugin_consents();
    match command {
        PluginsCommands::List => {
            // `plugin.list` sees awaiting + active with consent state —
            // richer than the on-disk scan and works bridged or local.
            let t = Transport::resolve(&config, out, out.local).await?;
            let infos = t.cap("plugin.list", json!({})).await?;
            out.emit(&infos, |o, v| {
                let rows: Vec<Vec<String>> = v["plugins"]
                    .as_array()
                    .map(|ps| {
                        ps.iter()
                            .map(|p| {
                                let consented = p["consented"].as_bool().unwrap_or(false);
                                vec![
                                    p["id"].as_str().unwrap_or("").to_string(),
                                    p["version"].as_str().unwrap_or("—").to_string(),
                                    p["publisher"].as_str().unwrap_or("—").to_string(),
                                    p["capabilities"]
                                        .as_array()
                                        .map(Vec::len)
                                        .unwrap_or(0)
                                        .to_string(),
                                    if consented {
                                        o.state_text("consented")
                                    } else {
                                        "awaiting consent".to_string()
                                    },
                                ]
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                table::render_or_empty(
                    o,
                    &["ID", "VERSION", "PUBLISHER", "CAPS", "STATE"],
                    rows,
                    "no plugins installed — `plugins search` browses the catalog",
                );
            });
            Ok(())
        }
        PluginsCommands::Install { target } => {
            let path = PathBuf::from(&target);
            if !path.exists() {
                anyhow::bail!(
                    "no file at {target} — pass a plugin's .wasm path, or a \
                     catalog plugin id from `plugins search`"
                );
            }
            let mut reserved: std::collections::HashSet<String> =
                remotease_platform_caps::capabilities()
                    .iter()
                    .map(|cap| cap.name().to_string())
                    .collect();
            let vps_as_plugin = std::env::var("REMOTEASE_VPS_AS_PLUGIN").is_ok_and(|v| v == "1");
            if !vps_as_plugin {
                reserved.extend(
                    remotease_app_vps::capabilities()
                        .iter()
                        .map(|cap| cap.name().to_string()),
                );
            }
            let market_as_plugin =
                std::env::var("REMOTEASE_MARKET_AS_PLUGIN").is_ok_and(|v| v == "1");
            if !market_as_plugin {
                reserved.extend(
                    remotease_app_marketplace::capabilities()
                        .iter()
                        .map(|cap| cap.name().to_string()),
                );
            }
            let dev_as_plugin = std::env::var("REMOTEASE_DEV_AS_PLUGIN").is_ok_and(|v| v == "1");
            if !dev_as_plugin {
                reserved.extend(
                    remotease_app_dev::capabilities()
                        .iter()
                        .map(|cap| cap.name().to_string()),
                );
            }
            let clis_as_plugin = std::env::var("REMOTEASE_CLIS_AS_PLUGIN").is_ok_and(|v| v == "1");
            if !clis_as_plugin {
                reserved.extend(
                    remotease_app_clis::capabilities()
                        .iter()
                        .map(|cap| cap.name().to_string()),
                );
            }
            reserved.extend(
                remotease_app_localvm::capabilities(config.data_dir.clone())
                    .iter()
                    .map(|cap| cap.name().to_string()),
            );
            reserved.extend(
                remotease_platform_caps::plugin_admin::CAP_NAMES
                    .iter()
                    .map(|name| name.to_string()),
            );
            let info =
                remotease_core::plugins::install(&plugins_dir, &path, &reserved, &consents).await?;
            out.emit(&serde_json::to_value(&info)?, |o, v| {
                o.success(format!(
                    "installed {} ({})",
                    v["id"].as_str().unwrap_or(""),
                    v["version"].as_str().unwrap_or("")
                ));
                let needs = v["required_caps"].as_array().map(Vec::len).unwrap_or(0);
                if needs > 0 {
                    o.hint(format!(
                        "it requests {needs} cap(s) — activate with `remotease plugins consent {}`",
                        v["id"].as_str().unwrap_or("")
                    ));
                }
            });
            Ok(())
        }
        PluginsCommands::Keygen { out: out_path } => {
            let key = remotease_core::plugins::keygen();
            remotease_core::plugins::write_key_file(&key, &out_path)?;
            let pubkey = remotease_core::plugins::encode_pubkey(&key.verifying_key());
            out.success(format!("secret key written to {}", out_path.display()));
            out.emit(&json!({ "public_key": pubkey }), |o, _| {
                println!("public key: {pubkey}");
                o.hint(format!(
                    "trust it with: remotease plugins trust add <name> {pubkey}"
                ));
            });
            Ok(())
        }
        PluginsCommands::Sign {
            path,
            publisher,
            key,
        } => {
            let key = remotease_core::plugins::read_key_file(&key)?;
            let sig_path = remotease_core::plugins::sign_plugin_file(&path, &publisher, &key)?;
            out.emit(&json!({ "sig": sig_path.display().to_string() }), |o, _| {
                o.success(format!(
                    "signed {} as {publisher} -> {}",
                    path.display(),
                    sig_path.display()
                ));
            });
            Ok(())
        }
        PluginsCommands::Trust { command } => {
            let publishers = inventory.publishers();
            match command {
                TrustCommands::Add { name, pubkey } => {
                    remotease_inventory::validate_publisher_name(&name)?;
                    remotease_core::plugins::decode_pubkey(&pubkey)
                        .with_context(|| format!("invalid public key for '{name}'"))?;
                    let added_at = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs() as i64;
                    publishers
                        .add(&remotease_inventory::Publisher {
                            name: name.clone(),
                            pubkey,
                            added_by: Some("human".to_string()),
                            added_at: Some(added_at),
                        })
                        .await?;
                    out.success(format!("trusted publisher {name}"));
                    Ok(())
                }
                TrustCommands::Remove { name } => {
                    if !out.yes
                        && out.tty_in
                        && !prompt::confirm(&format!("Stop trusting {name}?"), false)?
                    {
                        out.note("unchanged");
                        return Ok(());
                    }
                    if publishers.remove(&name).await? {
                        out.success(format!("removed {name}"));
                    } else {
                        out.note(format!("{name} was not trusted"));
                    }
                    Ok(())
                }
                TrustCommands::List => {
                    let v = serde_json::to_value(publishers.list().await?)?;
                    out.emit(&v, |o, v| {
                        let rows: Vec<Vec<String>> = v
                            .as_array()
                            .map(|ps| {
                                ps.iter()
                                    .map(|p| {
                                        vec![
                                            p["name"].as_str().unwrap_or("").to_string(),
                                            p["pubkey"].as_str().unwrap_or("").to_string(),
                                        ]
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        table::render_or_empty(
                            o,
                            &["PUBLISHER", "PUBLIC KEY"],
                            rows,
                            "no trusted publishers — `plugins keygen` + `trust add` to add",
                        );
                    });
                    Ok(())
                }
            }
        }
        // Search/Outdated/Update/Consent/Revoke and catalog-id Install
        // returned before opening the inventory.
        _ => unreachable!("catalog commands returned before opening the inventory"),
    }
}

/// `remotease plugins search [query]` — `plugin.index` over the local
/// API; `query` filters id/name/publisher/description, case-insensitive.
async fn plugins_search(config: Config, out: &Out, query: Option<&str>) -> Result<()> {
    let t = Transport::bridged(&config, "plugins search").await?;
    let out_v = t.cap("plugin.index", json!({})).await?;
    let mut entries: Vec<Value> = out_v["entries"].as_array().cloned().unwrap_or_default();
    if let Some(needle) = query.map(str::to_lowercase) {
        entries.retain(|e| {
            ["id", "name", "publisher", "description"]
                .iter()
                .any(|key| {
                    e[key]
                        .as_str()
                        .is_some_and(|v| v.to_lowercase().contains(&needle))
                })
        });
    }
    let payload = json!({
        "generated_at": out_v["generated_at"],
        "source": out_v["source"],
        "entries": entries,
    });
    out.emit(&payload, |o, v| {
        // The catalog's source URL is part of the payload's identity —
        // it tells you which signed index these rows came from.
        if let Some(source) = v["source"].as_str() {
            println!("catalog: {source}");
        }
        let rows: Vec<Vec<String>> = v["entries"]
            .as_array()
            .map(|es| {
                es.iter()
                    .map(|e| {
                        vec![
                            e["id"].as_str().unwrap_or("").to_string(),
                            e["name"].as_str().unwrap_or("").to_string(),
                            e["version"].as_str().unwrap_or("—").to_string(),
                            e["publisher"].as_str().unwrap_or("—").to_string(),
                            e["description"].as_str().unwrap_or("").to_string(),
                        ]
                    })
                    .collect()
            })
            .unwrap_or_default();
        table::render_or_empty(
            o,
            &["ID", "NAME", "VERSION", "PUBLISHER", "DESCRIPTION"],
            rows,
            "no matching catalog entries",
        );
    });
    Ok(())
}

/// `remotease plugins outdated` — `plugin.outdated` over the local API.
async fn plugins_outdated(config: Config, out: &Out) -> Result<()> {
    let t = Transport::bridged(&config, "plugins outdated").await?;
    let v = t.cap("plugin.outdated", json!({})).await?;
    out.emit(&v, |o, v| {
        let rows: Vec<Vec<String>> = v["updates"]
            .as_array()
            .map(|ps| {
                ps.iter()
                    .map(|p| {
                        vec![
                            p["plugin_id"].as_str().unwrap_or("").to_string(),
                            p["installed_version"].as_str().unwrap_or("—").to_string(),
                            p["latest_version"].as_str().unwrap_or("—").to_string(),
                            o.state_text(p["kind"].as_str().unwrap_or("current")),
                        ]
                    })
                    .collect()
            })
            .unwrap_or_default();
        table::render_or_empty(
            o,
            &["PLUGIN", "INSTALLED", "LATEST", "STATE"],
            rows,
            "everything is current",
        );
    });
    Ok(())
}

/// `plugins install <id>` / `plugins update <id>` — submit the staging
/// job (`plugin.install`/`plugin.update`) through the shared job flow:
/// the log streams to stderr and the result prints at the end.
async fn plugins_registry_stage(
    config: &Config,
    out: &Out,
    cap: &str,
    plugin_id: &str,
    verb: &str,
) -> Result<()> {
    let t = Transport::bridged(config, "plugins install|update").await?;
    let v = crate::cli::submit_job(&t, out, cap, json!({ "plugin_id": plugin_id }), cap).await?;
    out.emit(&v, |o, v| {
        o.success(format!("{verb} {}", plugin_id));
        if !matches!(o.mode, Mode::Json | Mode::Yaml) {
            println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
        }
    });
    Ok(())
}

/// `plugins consent <id>` — the human-only consent gate. Show exactly
/// what the plugin asks for before asking the human to type yes.
async fn plugins_consent(config: &Config, out: &Out, plugin_id: &str) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let list = t.cap("plugin.list", json!({})).await?;
    let plugin = list["plugins"]
        .as_array()
        .and_then(|ps| {
            ps.iter()
                .find(|p| p["id"].as_str() == Some(plugin_id))
                .cloned()
        })
        .ok_or_else(|| anyhow::anyhow!("no plugin {plugin_id:?} installed — `plugins list`"))?;
    let required: Vec<String> = plugin["required_caps"]
        .as_array()
        .map(|cs| {
            cs.iter()
                .filter_map(|c| c.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let sha = plugin["wasm_sha256"].as_str().map(str::to_string);
    if plugin["consented"].as_bool().unwrap_or(false) {
        out.note(format!("{plugin_id} is already consented"));
        return Ok(());
    }
    // Show the grant surface before asking — the sha binds the consent
    // to these exact bytes.
    if !matches!(out.mode, Mode::Json | Mode::Yaml) {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "id": plugin_id,
                "version": plugin["version"],
                "capabilities": plugin["capabilities"],
                "requires": required,
            }))
            .unwrap_or_default()
        );
    }
    if !out.yes {
        let ok = if out.tty_in {
            prompt::confirm(&format!("Grant {plugin_id} those capabilities?"), false)?
        } else {
            anyhow::bail!("consent is a human act — re-run interactively or pass -y")
        };
        if !ok {
            out.note("unchanged");
            return Ok(());
        }
    }
    let mut input = json!({ "plugin_id": plugin_id });
    if let Some(sha) = sha {
        input["wasm_sha256"] = json!(sha);
    }
    let v = t.cap("plugin.consent", input).await?;
    out.emit(&v, |o, _| {
        o.success(format!("{plugin_id} consented — active now"))
    });
    Ok(())
}

/// `plugins revoke <id>` — deactivate without a restart.
async fn plugins_revoke(config: &Config, out: &Out, plugin_id: &str) -> Result<()> {
    if !out.yes {
        let ok = if out.tty_in {
            prompt::confirm(
                &format!("Revoke {plugin_id}'s consent and deactivate it?"),
                false,
            )?
        } else {
            anyhow::bail!("refusing to revoke {plugin_id} without -y")
        };
        if !ok {
            out.note("unchanged");
            return Ok(());
        }
    }
    let t = Transport::resolve(config, out, out.local).await?;
    let v = t
        .cap("plugin.revoke", json!({ "plugin_id": plugin_id }))
        .await?;
    out.emit(&v, |o, _| o.success(format!("{plugin_id} revoked")));
    Ok(())
}

/// `target` reads like a filesystem path (separator or `.wasm` suffix)
/// rather than a catalog plugin id (`^[a-z0-9][a-z0-9-]*$`).
fn looks_like_path(target: &str) -> bool {
    target.contains('/') || target.contains('\\') || target.ends_with(".wasm")
}
