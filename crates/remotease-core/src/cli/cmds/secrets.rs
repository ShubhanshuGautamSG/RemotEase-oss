//! `remotease secrets *` — seal material into the secrets store and
//! list opaque refs. Material never echoes, never lands in argv, and
//! never appears in `--json` output (only refs).

use std::io::Read;
use std::path::PathBuf;

use anyhow::Result;
use remotease_core::config::Config;
use serde_json::json;

use crate::cli::args::SecretsCommands;
use crate::cli::out::{Out, kv_block};
use crate::cli::transport::Transport;
use crate::cli::{prompt, table};

pub async fn secrets(config: &Config, out: &Out, command: SecretsCommands) -> Result<()> {
    match command {
        SecretsCommands::Put { kind, stdin, file } => put(config, out, &kind, stdin, file).await,
        SecretsCommands::NewKey { label } => new_key(config, out, &label).await,
        SecretsCommands::List => list(config, out).await,
    }
}

async fn put(
    config: &Config,
    out: &Out,
    kind: &str,
    use_stdin: bool,
    file: Option<PathBuf>,
) -> Result<()> {
    if kind != "password" && kind != "key" {
        anyhow::bail!("kind must be `password` or `key`");
    }
    let value = if let Some(path) = file {
        std::fs::read_to_string(&path)
            .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?
            .trim_end_matches(['\n', '\r'])
            .to_string()
    } else if use_stdin {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        buf.trim_end_matches(['\n', '\r']).to_string()
    } else {
        prompt::password(&format!("{kind} value (sealed, never echoed)"))?
    };
    if value.is_empty() {
        anyhow::bail!("empty secret — nothing to seal");
    }
    let t = Transport::resolve(config, out, out.local).await?;
    let v = t
        .cap("secrets.put", json!({ "kind": kind, "value": value }))
        .await?;
    out.emit(&v, |o, v| {
        o.success("sealed");
        println!(
            "{}",
            kv_block(o, &[("ref", v["ref"].as_str().unwrap_or("").to_string())])
        );
    });
    Ok(())
}

async fn new_key(config: &Config, out: &Out, label: &str) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let v = t.cap("secrets.new_key", json!({ "label": label })).await?;
    out.emit(&v, |o, v| {
        println!(
            "{}",
            kv_block(
                o,
                &[
                    (
                        "public key",
                        v["public_key"].as_str().unwrap_or("").to_string()
                    ),
                    ("ref", v["ref"].as_str().unwrap_or("").to_string()),
                ]
            )
        );
        o.hint("the private half is sealed — only the ref above can address it");
    });
    Ok(())
}

/// `secrets list` goes through `secrets.list` like every other read —
/// bridged it reads the serve's already-open store, which is the only
/// way to list while `serve` holds the on-disk lock.
async fn list(config: &Config, out: &Out) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let v = t.cap("secrets.list", json!({})).await?;
    out.emit(&v, |o, v| {
        let rows: Vec<Vec<String>> = v["secrets"]
            .as_array()
            .map(|ms| {
                ms.iter()
                    .map(|m| {
                        vec![
                            m["ref"].as_str().unwrap_or("").to_string(),
                            m["kind"].as_str().unwrap_or("").to_string(),
                            m["created_at"].to_string(),
                        ]
                    })
                    .collect()
            })
            .unwrap_or_default();
        table::render_or_empty(
            o,
            &["REF", "KIND", "CREATED"],
            rows,
            "no secrets — `remotease secrets put <kind>` seals one",
        );
    });
    Ok(())
}
