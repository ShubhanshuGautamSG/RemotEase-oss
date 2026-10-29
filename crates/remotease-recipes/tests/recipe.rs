use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use remotease_recipes::{Recipe, RecipeError, Vars, run_recipe_steps};
use remotease_registry::{CapabilityError, JobRun, StepStatus};
use serde_json::{Value, json};

const YAML: &[u8] = br#"
name: test-recipe
version: "1.0.0"
vars: [user, port]
secret_vars: [token]
steps:
  - name: step_one
    check: "id {{user}}"
    run: "echo {{user}} {{port}} {{token}}"
    verify: "true"
  - name: step_two
    destructive: true
    run: "rm -rf {{user}}"
"#;

fn vars() -> Vars {
    let mut v = Vars::new();
    v.insert("user", "alice");
    v.insert("port", "22");
    v
}

fn secrets() -> Vars {
    let mut v = Vars::new();
    v.insert("token", "super-secret-value");
    v
}

#[test]
fn loads_declared_vars_and_computes_checksum() {
    let r = Recipe::load(YAML).unwrap();
    assert_eq!(r.name, "test-recipe");
    assert_eq!(r.steps.len(), 2);
    assert!(r.steps[1].destructive);
    assert_eq!(r.checksum.len(), 64);
}

#[test]
fn unknown_template_var_is_rejected_at_load() {
    let bad = String::from_utf8_lossy(YAML).replace("{{port}}", "{{nope}}");
    assert!(matches!(
        Recipe::load(bad.as_bytes()),
        Err(RecipeError::UnknownVar { .. })
    ));
}

#[test]
fn render_for_exec_substitutes_real_secret_value() {
    let r = Recipe::load(YAML).unwrap();
    let rendered = r.render_for_exec(&vars(), &secrets());
    assert!(rendered[0].run.contains("super-secret-value"));
}

#[test]
fn render_for_log_redacts_secret_vars() {
    let r = Recipe::load(YAML).unwrap();
    let rendered = r.render_for_log(&vars());
    assert!(!rendered[0].run.contains("super-secret-value"));
    assert!(rendered[0].run.contains("***"));
    // Non-secret vars still render for real — only secret_vars are redacted.
    assert!(rendered[0].run.contains("alice"));
}

/// Redaction is decided from the key, never the value: a real value that
/// happens to be the literal `***` marker must still be shell-quoted on the
/// exec path, not emitted bare (the quoting-bypass the `Resolved` enum
/// closed). Guards against a command-injection / glob-injection regression.
#[test]
fn exec_path_quotes_a_value_equal_to_the_redaction_marker() {
    let r = Recipe::load(YAML).unwrap();
    let mut v = Vars::new();
    v.insert("user", "***");
    v.insert("port", "22");
    let mut s = Vars::new();
    s.insert("token", "t");
    let rendered = r.render_for_exec(&v, &s);
    // shq wraps in single quotes — the bare glob `***` must never appear
    // unquoted in the command.
    assert!(
        rendered[0].run.contains("'***'"),
        "a literal *** value must be shell-quoted on the exec path: {:?}",
        rendered[0].run
    );
}

// ——— run_recipe_steps ———
//
// A minimal fake JobRun recording checkpoint/log/step calls, and a fake
// exec() keyed by command string, prove run_recipe_steps's sequencing:
// check-hit skips with Skipped, a run failure reports Failed and stops,
// everything else reports Running then Done in order.

#[derive(Default)]
struct FakeJobState {
    checkpoints: Vec<String>,
    logs: Vec<String>,
    steps: Vec<(String, StepStatus)>,
}

struct FakeJob {
    state: Arc<Mutex<FakeJobState>>,
}

impl FakeJob {
    fn new() -> (Self, Arc<Mutex<FakeJobState>>) {
        let state = Arc::new(Mutex::new(FakeJobState::default()));
        (
            Self {
                state: state.clone(),
            },
            state,
        )
    }
}

#[async_trait]
impl JobRun for FakeJob {
    async fn checkpoint(&self, step: &str) -> Result<(), CapabilityError> {
        self.state
            .lock()
            .unwrap()
            .checkpoints
            .push(step.to_string());
        Ok(())
    }
    async fn log(&self, line: &str) -> Result<(), CapabilityError> {
        self.state.lock().unwrap().logs.push(line.to_string());
        Ok(())
    }
    async fn step(&self, name: &str, status: StepStatus) -> Result<(), CapabilityError> {
        self.state
            .lock()
            .unwrap()
            .steps
            .push((name.to_string(), status));
        Ok(())
    }
}

fn rendered_step(
    name: &str,
    check: Option<&str>,
    run: &str,
    verify: Option<&str>,
) -> remotease_recipes::RenderedStep {
    remotease_recipes::RenderedStep {
        name: name.to_string(),
        check: check.map(str::to_string),
        run: run.to_string(),
        verify: verify.map(str::to_string),
        destructive: false,
    }
}

/// A fake `exec` keyed by command string: returns the mapped
/// `{"exit_code", "stderr"}` response, or a default exit-0 success for any
/// command not explicitly mapped (e.g. a `check` probe meant to "miss" so
/// the step actually runs).
fn fake_exec(
    responses: HashMap<String, Value>,
) -> impl Fn(String) -> std::future::Ready<Result<Value, CapabilityError>> + Clone {
    let responses = Arc::new(responses);
    move |cmd: String| {
        let out = responses
            .get(&cmd)
            .cloned()
            .unwrap_or_else(|| json!({"exit_code": 0, "stderr": ""}));
        std::future::ready(Ok(out))
    }
}

#[tokio::test]
async fn happy_path_reports_running_then_done_in_order() {
    let steps = vec![
        rendered_step("step_one", None, "echo one", None),
        rendered_step("step_two", None, "echo two", None),
    ];
    let (job, state) = FakeJob::new();
    let exec = fake_exec(HashMap::new());

    let ran = run_recipe_steps(&steps, &steps, &job, exec).await.unwrap();

    assert_eq!(ran, vec!["step_one".to_string(), "step_two".to_string()]);
    let s = state.lock().unwrap();
    assert_eq!(s.checkpoints, vec!["step_one", "step_two"]);
    assert_eq!(
        s.steps,
        vec![
            ("step_one".to_string(), StepStatus::Running),
            ("step_one".to_string(), StepStatus::Done),
            ("step_two".to_string(), StepStatus::Running),
            ("step_two".to_string(), StepStatus::Done),
        ]
    );
}

#[tokio::test]
async fn a_check_hit_skips_the_step_without_running_it() {
    let steps = vec![rendered_step(
        "step_one",
        Some("id alice"),
        "useradd alice",
        None,
    )];
    let (job, state) = FakeJob::new();
    let mut responses = HashMap::new();
    responses.insert(
        "id alice".to_string(),
        json!({"exit_code": 0, "stderr": ""}),
    );
    responses.insert(
        "useradd alice".to_string(),
        json!({"exit_code": 1, "stderr": "should never run"}),
    );
    let exec = fake_exec(responses);

    let ran = run_recipe_steps(&steps, &steps, &job, exec).await.unwrap();

    assert!(ran.is_empty(), "a skipped step must not count as run");
    let s = state.lock().unwrap();
    assert_eq!(s.steps, vec![("step_one".to_string(), StepStatus::Skipped)]);
    assert!(s.logs.iter().any(|l| l.contains("already applied")));
}

#[tokio::test]
async fn a_failing_step_reports_failed_and_stops_before_the_next_step() {
    let steps = vec![
        rendered_step("step_one", None, "echo one", None),
        rendered_step("step_two", None, "false", None),
        rendered_step("step_three", None, "echo three", None),
    ];
    let (job, state) = FakeJob::new();
    let mut responses = HashMap::new();
    responses.insert(
        "false".to_string(),
        json!({"exit_code": 1, "stderr": "boom"}),
    );
    let exec = fake_exec(responses);

    let err = run_recipe_steps(&steps, &steps, &job, exec)
        .await
        .expect_err("a failing step must return an error");
    assert!(matches!(err, CapabilityError::Internal(_)));
    let msg = err.to_string();
    assert!(
        msg.contains("step_two"),
        "error should name the failed step: {msg}"
    );
    assert!(
        msg.contains("boom"),
        "error should carry the clipped stderr: {msg}"
    );

    let s = state.lock().unwrap();
    assert_eq!(
        s.steps,
        vec![
            ("step_one".to_string(), StepStatus::Running),
            ("step_one".to_string(), StepStatus::Done),
            ("step_two".to_string(), StepStatus::Running),
            ("step_two".to_string(), StepStatus::Failed),
        ],
        "step_three must never be reported — the loop stops at the failure"
    );
    assert_eq!(
        s.checkpoints,
        vec!["step_one", "step_two"],
        "step_three must never be checkpointed"
    );
}
