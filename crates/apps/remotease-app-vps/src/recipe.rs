//! Declarative hardening recipes: versioned, checksummed YAML documents that
//! drive dry-run preview, step execution, and approval gating from a single
//! source (spec §7.3).
//!
//! A recipe is data, not code: it cannot call platform APIs. Every `{{var}}`
//! interpolation is escaped through [`shq`], so rendered commands can never
//! carry unquoted caller data into a remote shell — the recipe author never
//! writes quoting, the renderer owns it.

use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Debug, thiserror::Error)]
pub enum RecipeError {
    #[error("recipe yaml error: {0}")]
    Yaml(#[from] serde_yaml::Error),
    #[error("recipe has no steps")]
    NoSteps,
    #[error("duplicate step name: {0}")]
    DuplicateStep(String),
    #[error("step {step} has an unclosed template variable")]
    UnclosedVar { step: String },
    #[error("step {step} uses unknown template variable {key:?}")]
    UnknownVar { step: String, key: String },
}

/// One ordered recipe step.
///
/// `check` is an idempotency probe: when it exits 0 the step is already
/// applied and `run` is skipped. `verify` runs after `run` and must exit 0.
/// `destructive` steps are the approval gate: the job runner pauses at their
/// checkpoint until a human approves.
#[derive(Debug, Clone)]
pub struct Step {
    pub name: String,
    pub check: Option<String>,
    pub run: String,
    pub verify: Option<String>,
    pub destructive: bool,
}

/// A step with every `{{var}}` resolved and shell-escaped.
#[derive(Debug, Clone)]
pub struct RenderedStep {
    pub name: String,
    pub check: Option<String>,
    pub run: String,
    pub verify: Option<String>,
    pub destructive: bool,
}

/// A loaded recipe. `checksum` is the SHA-256 hex of the exact file bytes —
/// it pins the document for audit rows and drift detection.
#[derive(Debug, Clone)]
pub struct Recipe {
    pub name: String,
    pub version: String,
    pub checksum: String,
    pub steps: Vec<Step>,
}

/// The variables a recipe may interpolate. The set is deliberately closed:
/// [`Recipe::load`] rejects templates naming anything else, so a typo'd
/// `{{usr}}` fails at parse time, never at render time.
#[derive(Debug, Clone)]
pub struct Vars {
    /// VPS display name (used as descriptive text, e.g. the GECOS field).
    pub name: String,
    /// The hardening user to create (the `deploy` sudo user).
    pub user: String,
    /// The SSH port the box listens on — kept open by the firewall step.
    pub ssh_port: u16,
    /// OpenSSH public key line installed for `user` (`ssh-ed25519 AAAA…`).
    pub pubkey: String,
}

impl Vars {
    const KEYS: &[&str] = &["name", "user", "ssh_port", "pubkey"];

    fn get(&self, key: &str) -> Option<String> {
        match key {
            "name" => Some(self.name.clone()),
            "user" => Some(self.user.clone()),
            "ssh_port" => Some(self.ssh_port.to_string()),
            "pubkey" => Some(self.pubkey.clone()),
            _ => None,
        }
    }
}

/// Shell-quote a value for safe interpolation: wrap in single quotes with
/// every embedded `'` emitted as `'\''`. Unconditionally applied to every
/// template variable — no caller data reaches the shell unquoted.
pub fn shq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[derive(Deserialize)]
struct RawRecipe {
    name: String,
    version: String,
    #[serde(default)]
    steps: Vec<RawStep>,
}

#[derive(Deserialize)]
struct RawStep {
    name: String,
    #[serde(default)]
    check: Option<String>,
    #[serde(default)]
    run: String,
    #[serde(default)]
    verify: Option<String>,
    #[serde(default)]
    destructive: bool,
}

impl Recipe {
    /// Parse a recipe document and pin its checksum. Template variables are
    /// validated here against [`Vars::KEYS`] so [`Recipe::render`] is
    /// infallible.
    pub fn load(bytes: &[u8]) -> Result<Recipe, RecipeError> {
        let raw: RawRecipe = serde_yaml::from_slice(bytes)?;
        if raw.steps.is_empty() {
            return Err(RecipeError::NoSteps);
        }
        let mut steps = Vec::with_capacity(raw.steps.len());
        for s in raw.steps {
            if steps.iter().any(|p: &Step| p.name == s.name) {
                return Err(RecipeError::DuplicateStep(s.name));
            }
            for field in [
                Some(s.run.as_str()),
                s.check.as_deref(),
                s.verify.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                for key in template_keys(&s.name, field)? {
                    if !Vars::KEYS.contains(&key.as_str()) {
                        return Err(RecipeError::UnknownVar {
                            step: s.name.clone(),
                            key,
                        });
                    }
                }
            }
            steps.push(Step {
                name: s.name,
                check: s.check,
                run: s.run,
                verify: s.verify,
                destructive: s.destructive,
            });
        }
        let checksum = {
            let digest = Sha256::digest(bytes);
            let mut out = String::with_capacity(64);
            for b in digest {
                use std::fmt::Write as _;
                let _ = write!(out, "{b:02x}");
            }
            out
        };
        Ok(Recipe {
            name: raw.name,
            version: raw.version,
            checksum,
            steps,
        })
    }

    /// Resolve every template variable through [`shq`].
    pub fn render(&self, vars: &Vars) -> Vec<RenderedStep> {
        self.steps
            .iter()
            .map(|s| RenderedStep {
                name: s.name.clone(),
                check: s.check.as_ref().map(|c| render(c, vars)),
                run: render(&s.run, vars),
                verify: s.verify.as_ref().map(|v| render(v, vars)),
                destructive: s.destructive,
            })
            .collect()
    }
}

/// Every `{{key}}` in `template`, in order. Errors on an unclosed `{{`.
fn template_keys(step: &str, template: &str) -> Result<Vec<String>, RecipeError> {
    let mut keys = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            return Err(RecipeError::UnclosedVar {
                step: step.to_string(),
            });
        };
        keys.push(after[..end].trim().to_string());
        rest = &after[end + 2..];
    }
    Ok(keys)
}

/// Replace `{{key}}` spans with `shq(value)`. Keys were validated by
/// [`Recipe::load`], so lookups cannot fail.
fn render(template: &str, vars: &Vars) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            // Unreachable: load() rejects unclosed variables.
            out.push_str(&rest[start..]);
            break;
        };
        let key = after[..end].trim();
        let Some(value) = vars.get(key) else {
            // Unreachable: load() rejects unknown variables.
            out.push_str(&rest[start..]);
            break;
        };
        out.push_str(&shq(&value));
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}
