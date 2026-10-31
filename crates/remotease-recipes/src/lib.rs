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

#[cfg(not(target_arch = "wasm32"))]
use remotease_registry::{CapabilityError, JobRun, StepStatus};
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
                    if !raw
                        .vars
                        .iter()
                        .chain(raw.secret_vars.iter())
                        .any(|k| k == &key)
                    {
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

/// Run every step of `exec_steps`/`log_steps` (same-length, same-order
/// pairs from [`Recipe::render_for_exec`]/[`Recipe::render_for_log`])
/// against `exec`, checkpointing and reporting structured step status as
/// it goes. `exec` is injected so callers keep their own vps-id-scoping
/// and (for `vps.harden`) sudo-wrapping — this function only owns the
/// check/run/verify/checkpoint/log/step sequencing, which was previously
/// duplicated across `vps.harden`, `util.gh_runner.setup`, and
/// `util.gh_runner.remove`.
///
/// Returns the names of every step that actually ran (not `Skipped`), in
/// order — callers that need that list (today, none do beyond logging)
/// can use it; nothing is lost relative to the three duplicated versions.
#[cfg(not(target_arch = "wasm32"))]
pub async fn run_recipe_steps<F, Fut>(
    exec_steps: &[RenderedStep],
    log_steps: &[RenderedStep],
    job: &dyn JobRun,
    exec: F,
) -> Result<Vec<String>, CapabilityError>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<serde_json::Value, CapabilityError>>,
{
    let mut ran = Vec::new();
    for (exec_step, log_step) in exec_steps.iter().zip(log_steps.iter()) {
        job.checkpoint(&exec_step.name).await?;
        if let Some(check) = &exec_step.check {
            let out = exec(check.clone()).await?;
            if out["exit_code"].as_i64() == Some(0) {
                job.log(&format!("{}: already applied", log_step.name))
                    .await?;
                job.step(&exec_step.name, StepStatus::Skipped).await?;
                continue;
            }
        }
        job.step(&exec_step.name, StepStatus::Running).await?;
        if !log_step.run.is_empty() {
            job.log(&format!("{}: {}", log_step.name, log_step.run))
                .await?;
        }
        let out = exec(exec_step.run.clone()).await?;
        if out["exit_code"].as_i64() != Some(0) {
            job.step(&exec_step.name, StepStatus::Failed).await?;
            return Err(CapabilityError::Internal(format!(
                "step {} failed (exit {}): {}",
                log_step.name,
                out["exit_code"],
                clip(out["stderr"].as_str().unwrap_or(""))
            )));
        }
        if let Some(verify) = &exec_step.verify {
            let out = exec(verify.clone()).await?;
            if out["exit_code"].as_i64() != Some(0) {
                job.step(&exec_step.name, StepStatus::Failed).await?;
                return Err(CapabilityError::Internal(format!(
                    "step {} failed verification (exit {}): {}",
                    log_step.name,
                    out["exit_code"],
                    clip(out["stderr"].as_str().unwrap_or(""))
                )));
            }
        }
        job.step(&exec_step.name, StepStatus::Done).await?;
        job.log(&format!("{}: ok", log_step.name)).await?;
        ran.push(exec_step.name.clone());
    }
    Ok(ran)
}

/// A recipe's rendered steps as the dry-run/preview output's `steps`
/// array. `RenderedStep` does not derive `Serialize`, so this hand-written
/// mapper is the shared way every recipe-driven capability (`vps.harden`,
/// `util.gh_runner.setup`/`remove`) turns a `&[RenderedStep]` into the
/// wire shape — moved here from `remotease-app-vps::core`, which
/// duplicated it, so a third copy was never written.
pub fn steps_json(steps: &[RenderedStep]) -> serde_json::Value {
    serde_json::Value::Array(
        steps
            .iter()
            .map(|s| {
                serde_json::json!({
                    "name": s.name,
                    "check": s.check,
                    "run": s.run,
                    "verify": s.verify,
                    "destructive": s.destructive,
                })
            })
            .collect(),
    )
}

/// Bounded stderr for failure messages, moved here from
/// `remotease-app-vps::core`/`remotease-app-utilities`'s copies (both of
/// which duplicated it) — the one copy the shared executor itself needs.
pub fn clip(s: &str) -> String {
    let trimmed = s.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    let start = chars.len().saturating_sub(256);
    chars[start..].iter().collect()
}

#[cfg(test)]
mod clip_tests {
    use super::clip;

    #[test]
    fn keeps_the_tail_not_the_head() {
        let noise = "notice noise ".repeat(30);
        let marker = "npm error: the real reason";
        let input = format!("{noise}{marker}");
        assert!(input.chars().count() > 256);
        let out = clip(&input);
        assert!(
            out.ends_with(marker),
            "expected tail to end with the real error, got: {out}"
        );
        assert!(
            !out.starts_with("notice noise"),
            "expected the noise prefix to be clipped away, got: {out}"
        );
    }

    #[test]
    fn multibyte_boundary_does_not_panic() {
        let stderr = format!("{}a", "é".repeat(300));
        let out = clip(&stderr);
        assert!(out.ends_with('a'));
        assert_eq!(out.chars().count(), 256);
    }
}
