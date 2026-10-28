//! Declarative recipes: versioned, checksummed YAML documents that drive
//! dry-run preview, step execution, and approval gating from a single
//! source. Extracted from `remotease-app-vps::recipe` (spec §7.3) and
//! generalized so any app can declare its own recipe without a Rust-side
//! struct change.
//!
//! A recipe is data, not code: it cannot call platform APIs. Every
//! `{{var}}` interpolation is escaped through [`shq`], so rendered
//! commands can never carry unquoted caller data into a remote shell — the
//! recipe author never writes quoting, the renderer owns it.
//!
//! The variable set is open: the allow-list of valid template keys lives
//! in the recipe document itself (`vars`/`secret_vars`), not in a Rust
//! constant, so a new recipe never needs a struct change here. A
//! `secret_vars` key carries a credential through execution without it
//! ever reaching a log, dry-run preview, or audit row — see
//! [`Recipe::render_for_exec`] vs [`Recipe::render_for_log`].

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
    #[error("var {0:?} declared in both vars and secret_vars")]
    VarInBothLists(String),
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
/// it pins the document for audit rows and drift detection. `vars` and
/// `secret_vars` are the document's declared, disjoint allow-lists of
/// template keys (populated from [`RawRecipe`] by [`Recipe::load`]).
#[derive(Debug, Clone)]
pub struct Recipe {
    pub name: String,
    pub version: String,
    pub checksum: String,
    pub vars: Vec<String>,
    pub secret_vars: Vec<String>,
    pub steps: Vec<Step>,
}

/// The variables a recipe interpolates. Open set: the allow-list of valid
/// keys lives in the recipe document (`vars`/`secret_vars`), not in Rust
/// code, so a new recipe never needs a struct change here.
#[derive(Debug, Clone, Default)]
pub struct Vars(std::collections::BTreeMap<String, String>);

impl Vars {
    pub fn new() -> Self {
        Self(std::collections::BTreeMap::new())
    }

    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<String>) -> &mut Self {
        self.0.insert(key.into(), value.into());
        self
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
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
    vars: Vec<String>,
    #[serde(default)]
    secret_vars: Vec<String>,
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
    /// validated here against the document's declared `vars`/`secret_vars`
    /// so [`Recipe::render_for_exec`]/[`Recipe::render_for_log`] are
    /// infallible.
    pub fn load(bytes: &[u8]) -> Result<Recipe, RecipeError> {
        let raw: RawRecipe = serde_yaml::from_slice(bytes)?;
        if raw.steps.is_empty() {
            return Err(RecipeError::NoSteps);
        }
        for key in &raw.vars {
            if raw.secret_vars.contains(key) {
                return Err(RecipeError::VarInBothLists(key.clone()));
            }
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
                    if !raw.vars.iter().chain(raw.secret_vars.iter()).any(|k| k == &key) {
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
            vars: raw.vars,
            secret_vars: raw.secret_vars,
            steps,
        })
    }

    /// Resolve every template variable to its real value, including
    /// `secret_vars`, through [`shq`]. The only form fit for the literal
    /// string handed to `ssh.exec` — never stored, never returned to a
    /// caller, never logged. This path never yields [`Resolved::Redacted`],
    /// so every interpolation is shell-quoted whatever the value's bytes —
    /// a secret whose literal value happened to be `"***"` is still quoted.
    pub fn render_for_exec(&self, vars: &Vars, secrets: &Vars) -> Vec<RenderedStep> {
        self.render_steps(|key| {
            vars.get(key)
                .or_else(|| secrets.get(key))
                .map(|v| Resolved::Value(v.to_string()))
        })
    }

    /// Resolve `vars` to their real values but redact every `secret_vars`
    /// key to [`Resolved::Redacted`] (rendered as `***`). The only form a
    /// caller may pass to `job.log`/`job.checkpoint`, or return from a
    /// dry-run preview. Redaction is decided from the key, never from the
    /// resolved value, so a non-secret var can never accidentally be
    /// treated as redacted (nor a secret escape redaction).
    pub fn render_for_log(&self, vars: &Vars) -> Vec<RenderedStep> {
        self.render_steps(|key| {
            if self.secret_vars.iter().any(|k| k == key) {
                Some(Resolved::Redacted)
            } else {
                vars.get(key).map(|v| Resolved::Value(v.to_string()))
            }
        })
    }

    fn render_steps(&self, resolve: impl Fn(&str) -> Option<Resolved>) -> Vec<RenderedStep> {
        self.steps
            .iter()
            .map(|s| RenderedStep {
                name: s.name.clone(),
                check: s.check.as_ref().map(|c| render(c, &resolve)),
                run: render(&s.run, &resolve),
                verify: s.verify.as_ref().map(|v| render(v, &resolve)),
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

/// The outcome of resolving one template key. Produced by the per-render
/// resolver closures and consumed by [`render`]. `Redacted` is produced
/// only by [`Recipe::render_for_log`] for a `secret_vars` key;
/// [`Recipe::render_for_exec`] only ever produces `Value`, so the exec path
/// can never skip shell-quoting.
enum Resolved {
    Value(String),
    Redacted,
}

/// Replace each `{{key}}` span with either `shq(value)` or, for a redacted
/// key, the bare `***` marker (never shell-executed — it only appears in
/// log/dry-run output, which the exec path never produces). Shell-quoting
/// is driven by the [`Resolved`] variant, not by inspecting the value, so a
/// real value can never dodge `shq`. Keys were validated by
/// [`Recipe::load`], so lookups cannot fail.
fn render(template: &str, resolve: &impl Fn(&str) -> Option<Resolved>) -> String {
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
        let Some(resolved) = resolve(key) else {
            // Unreachable: load() rejects unknown variables.
            out.push_str(&rest[start..]);
            break;
        };
        match resolved {
            Resolved::Redacted => out.push_str("***"),
            Resolved::Value(v) => out.push_str(&shq(&v)),
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}
