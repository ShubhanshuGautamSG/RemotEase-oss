use remotease_app_utilities::core::{self, CoreError};
use remotease_recipes::Vars;
use serde_json::json;

#[test]
fn setup_input_applies_defaults_and_validates_name() {
    let parsed = core::setup_input(&json!({
        "vps_id": 1,
        "repo_url": "https://github.com/acme/widgets",
        "token": "ghs_abc123"
    }))
    .unwrap();
    assert_eq!(parsed.name, "default");
    assert_eq!(parsed.labels, "self-hosted");

    let err = core::setup_input(&json!({
        "vps_id": 1, "repo_url": "https://github.com/acme/widgets",
        "token": "ghs_abc123", "name": "BAD NAME"
    }))
    .unwrap_err();
    assert!(matches!(err, CoreError::InvalidInput(_)));
}

#[test]
fn setup_input_rejects_a_non_github_repo_url() {
    let err = core::setup_input(&json!({
        "vps_id": 1, "repo_url": "https://example.com/acme/widgets", "token": "x"
    }))
    .unwrap_err();
    assert!(matches!(err, CoreError::InvalidInput(_)));
}

#[test]
fn setup_input_rejects_empty_token_and_nonpositive_vps() {
    assert!(
        core::setup_input(&json!({
            "vps_id": 0, "repo_url": "https://github.com/a/b", "token": "x"
        }))
        .is_err()
    );
    assert!(
        core::setup_input(&json!({
            "vps_id": 1, "repo_url": "https://github.com/a/b", "token": "   "
        }))
        .is_err()
    );
}

#[test]
fn recipe_loads_declares_token_secret_and_gates_register() {
    let recipe = core::gh_runner_setup_recipe().unwrap();
    assert!(recipe.secret_vars.contains(&"token".to_string()));
    assert!(
        recipe
            .steps
            .iter()
            .any(|s| s.name == "register_and_start" && s.destructive),
        "register_and_start must be the destructive approval gate"
    );
}

#[test]
fn recipe_renders_cleanly_and_redacts_token_only_in_logs() {
    let recipe = core::gh_runner_setup_recipe().unwrap();
    let mut vars = Vars::new();
    vars.insert("user", "github-runner");
    vars.insert("repo_url", "https://github.com/acme/widgets");
    vars.insert("runner_name", "default");
    vars.insert("labels", "self-hosted");
    vars.insert("tarball_url", "https://github.com/actions/runner/releases/download/v2.338.1/actions-runner-linux-x64-2.338.1.tar.gz");
    vars.insert(
        "runner_sha256",
        "08e9ccb3604d2462c24b5e33604dc30810296ca15cc65f23cffd4317eb144c37",
    );
    vars.insert("work_dir", "/opt/gh-runner/default");
    let mut secrets = Vars::new();
    secrets.insert("token", "ghs_SECRETMARKER");

    let exec = recipe.render_for_exec(&vars, &secrets);
    for step in &exec {
        for field in [Some(&step.run), step.check.as_ref(), step.verify.as_ref()]
            .into_iter()
            .flatten()
        {
            assert!(
                !field.contains("{{"),
                "unrendered template in {}: {field}",
                step.name
            );
        }
    }
    let fetch = exec.iter().find(|s| s.name == "fetch_runner").unwrap();
    assert!(
        fetch
            .run
            .contains("08e9ccb3604d2462c24b5e33604dc30810296ca15cc65f23cffd4317eb144c37")
    );
    assert!(
        fetch
            .run
            .contains("actions-runner-linux-x64-2.338.1.tar.gz")
    );
    let configure = exec.iter().find(|s| s.name == "configure").unwrap();
    assert!(
        configure.run.contains("ghs_SECRETMARKER"),
        "exec path must carry the real token"
    );

    let logged = recipe.render_for_log(&vars);
    let configure_log = logged.iter().find(|s| s.name == "configure").unwrap();
    assert!(
        !configure_log.run.contains("ghs_SECRETMARKER"),
        "token must not appear in log render"
    );
    assert!(configure_log.run.contains("***"));
}

#[test]
fn runner_release_maps_arches_and_rejects_unknown() {
    assert!(
        core::runner_release("x86_64")
            .unwrap()
            .url
            .contains("linux-x64")
    );
    assert!(
        core::runner_release("aarch64")
            .unwrap()
            .url
            .contains("linux-arm64")
    );
    assert_eq!(core::runner_release("x86_64").unwrap().version, "2.338.1");
    assert!(core::runner_release("riscv64").is_err());
}

#[test]
fn remove_recipe_loads_and_is_fully_destructive() {
    let recipe = core::gh_runner_remove_recipe().unwrap();
    assert!(recipe.secret_vars.contains(&"token".to_string()));
    assert!(recipe.steps.iter().all(|s| s.destructive));
}

#[test]
fn remove_input_validates_name_and_token() {
    assert!(core::remove_input(&json!({"vps_id": 1, "name": "default", "token": "t"})).is_ok());
    assert!(core::remove_input(&json!({"vps_id": 1, "name": "BAD", "token": "t"})).is_err());
    assert!(core::remove_input(&json!({"vps_id": 1, "name": "default", "token": ""})).is_err());
}
