use remotease_recipes::{Recipe, RecipeError, Vars};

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
