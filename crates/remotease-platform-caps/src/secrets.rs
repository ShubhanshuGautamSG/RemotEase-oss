//! `secrets.put` / `secrets.new_key` — the only way key material enters the
//! platform. Callers hand over bytes and get back an opaque [`SecretRef`];
//! the value is never logged, never echoed, and audits see only the hashed
//! input (the registry's `input_hash` already guarantees this — capability
//! code still never touches the raw value after `put`).

use std::sync::Arc;

use async_trait::async_trait;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use remotease_secrets::{ExposeSecret, SecretKind, SecretString};
use russh::keys::{Algorithm, PrivateKey};
use serde_json::{Value, json};

fn internal(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::Internal(msg.into())
}

/// `secrets.put{kind: "password"|"key", value, passphrase?} → {ref}` — seal
/// caller-supplied material under an opaque ref. A `passphrase` (key kind
/// only) unlocks an encrypted private key; the key is sealed decrypted
/// (the store is itself encrypted), so every SSH consumer reads it as-is.
pub struct SecretsPutCapability;

#[async_trait]
impl Capability for SecretsPutCapability {
    fn name(&self) -> &'static str {
        "secrets.put"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["password", "key"] },
                    "value": { "type": "string" },
                    "passphrase": { "type": "string" }
                },
                "required": ["kind", "value"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": { "ref": { "type": "string" } },
                "required": ["ref"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let kind = match input["kind"].as_str() {
            Some("password") => SecretKind::Password,
            Some("key") => SecretKind::SshKey,
            _ => {
                return Err(CapabilityError::InvalidInput(
                    "kind must be \"password\" or \"key\"".to_string(),
                ));
            }
        };
        // Wrap immediately — the raw string is never copied elsewhere.
        let value = SecretString::from(
            input["value"]
                .as_str()
                .ok_or_else(|| CapabilityError::InvalidInput("value must be a string".to_string()))?
                .to_string(),
        );

        let passphrase = match input["passphrase"].as_str() {
            None | Some("") => None,
            Some(_) if kind != SecretKind::SshKey => {
                return Err(CapabilityError::InvalidInput(
                    "passphrase only applies to kind \"key\"".to_string(),
                ));
            }
            Some(p) => Some(SecretString::from(p.to_string())),
        };
        let value = match passphrase {
            Some(pw) => unlock_key(&value, &pw)?,
            None => value,
        };

        let secrets = Arc::clone(&ctx.secrets);
        let secret_ref = tokio::task::spawn_blocking(move || {
            secrets.put(kind, value.expose_secret().as_bytes())
        })
        .await
        .map_err(|e| internal(format!("secrets put panicked: {e}")))?
        .map_err(|e| internal(format!("could not store secret: {e}")))?;
        Ok(json!({ "ref": secret_ref.0 }))
    }
}

/// Decrypt a passphrase-protected private key and re-encode it unencrypted.
fn unlock_key(
    pem: &SecretString,
    passphrase: &SecretString,
) -> Result<SecretString, CapabilityError> {
    let key = PrivateKey::from_openssh(pem.expose_secret()).map_err(|e| {
        CapabilityError::InvalidInput(format!("not a valid OpenSSH private key: {e}"))
    })?;
    if !key.is_encrypted() {
        return Err(CapabilityError::InvalidInput(
            "that key is not passphrase-protected; omit the passphrase".to_string(),
        ));
    }
    let key = key
        .decrypt(passphrase.expose_secret())
        .map_err(|_| CapabilityError::InvalidInput("wrong passphrase for that key".to_string()))?;
    let out = key
        .to_openssh(russh::keys::ssh_key::LineEnding::LF)
        .map_err(|e| internal(format!("key encode failed: {e}")))?;
    Ok(SecretString::from(out.to_string()))
}

/// `secrets.list{} → {secrets: [{ref, kind, created_at}]}` — the
/// metadata surface behind `remotease secrets list`. Refs and kinds
/// only; material never leaves the store. This is also how `secrets
/// list` works while a `serve` is running: the bridged cap reads the
/// already-open store instead of contending for the on-disk lock.
pub struct SecretsListCapability;

#[async_trait]
impl Capability for SecretsListCapability {
    fn name(&self) -> &'static str {
        "secrets.list"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({ "type": "object", "additionalProperties": false }),
            output: json!({
                "type": "object",
                "properties": {
                    "secrets": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "ref": { "type": "string" },
                                "kind": { "type": "string" },
                                "created_at": { "type": "integer" }
                            },
                            "required": ["ref", "kind", "created_at"]
                        }
                    }
                },
                "required": ["secrets"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let _ = input;
        let secrets = Arc::clone(&ctx.secrets);
        let metas = tokio::task::spawn_blocking(move || secrets.list())
            .await
            .map_err(|e| internal(format!("secrets list panicked: {e}")))?;
        let rows: Vec<Value> = metas
            .iter()
            .map(|m| {
                json!({
                    "ref": m.secret_ref.0,
                    "kind": m.kind,
                    "created_at": m.created_at,
                })
            })
            .collect();
        Ok(json!({ "secrets": rows }))
    }
}

/// `secrets.new_key{label} → {ref, public_key}` — generate an ed25519 keypair,
/// seal the private half, and return its ref plus the OpenSSH public key
/// (label becomes the pubkey comment). This is the primitive `vps.harden`
/// needs before writing `authorized_keys`.
pub struct SecretsNewKeyCapability;

#[async_trait]
impl Capability for SecretsNewKeyCapability {
    fn name(&self) -> &'static str {
        "secrets.new_key"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "label": { "type": "string" }
                },
                "required": ["label"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "ref": { "type": "string" },
                    "public_key": { "type": "string" }
                },
                "required": ["ref", "public_key"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        // The label becomes the pubkey comment — a control char (\n, \r,
        // …) would let a caller smuggle extra lines into authorized_keys
        // or shell fragments into any command embedding the pubkey.
        let label = input["label"]
            .as_str()
            .ok_or_else(|| CapabilityError::InvalidInput("label must be a string".to_string()))?;
        if label.chars().any(char::is_control) {
            return Err(CapabilityError::InvalidInput(
                "label must not contain control characters".to_string(),
            ));
        }
        let label = label.to_string();

        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
            .map_err(|e| internal(format!("keygen failed: {e}")))?;
        let public_key = format!(
            "{} {}",
            key.public_key()
                .to_openssh()
                .map_err(|e| internal(format!("pubkey encode failed: {e}")))?,
            label
        );
        let pem = key
            .to_openssh(russh::keys::ssh_key::LineEnding::LF)
            .map_err(|e| internal(format!("key encode failed: {e}")))?;

        let secrets = Arc::clone(&ctx.secrets);
        let secret_ref =
            tokio::task::spawn_blocking(move || secrets.put(SecretKind::SshKey, pem.as_bytes()))
                .await
                .map_err(|e| internal(format!("secrets put panicked: {e}")))?
                .map_err(|e| internal(format!("could not store generated key: {e}")))?;

        Ok(json!({
            "ref": secret_ref.0,
            "public_key": public_key,
        }))
    }
}
