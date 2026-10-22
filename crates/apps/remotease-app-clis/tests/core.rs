//! M5 Task 6 acceptance (core): the `clis` app's pure core — the CLI
//! catalog, generated remote script text (probe / install / upgrade /
//! remove), probe-output parsing, input validation, and the schemas.
//! No registry, no SSH: every test asserts on generated text and parsed
//! values.

use remotease_app_clis::core::{self, Requires};
use serde_json::json;

#[test]
fn catalog_has_the_four_agentic_clis() {
    let names: Vec<&str> = core::CATALOG.iter().map(|t| t.name).collect();
    assert_eq!(names, ["claude-code", "codex", "gemini-cli", "aider"]);

    // npm tools need the managed node toolchain; aider needs python/uv.
    let claude = core::tool("claude-code").unwrap();
    assert!(matches!(claude.requires, Requires::Node));
    let aider = core::tool("aider").unwrap();
    assert!(matches!(aider.requires, Requires::Python));

    // Every row is complete — the fields the fleet jobs generate
    // scripts from are never empty.
    for t in core::CATALOG {
        assert!(!t.probe_cmd.is_empty(), "{} probe_cmd", t.name);
        assert!(!t.version_cmd.is_empty(), "{} version_cmd", t.name);
        assert!(!t.install.is_empty(), "{} install", t.name);
        assert!(!t.upgrade.is_empty(), "{} upgrade", t.name);
        assert!(!t.remove.is_empty(), "{} remove", t.name);
    }
}

#[test]
fn unknown_tool_is_rejected() {
    assert!(core::tool("cursor").is_err());
    let err = core::tool("claude'; rm -rf / #").unwrap_err();
    let msg = format!("{err:?}");
    assert!(msg.contains("unknown tool"), "got: {msg}");
}

#[test]
fn probe_script_covers_the_whole_catalog() {
    let script = core::probe_script();
    for t in core::CATALOG {
        assert!(
            script.contains(t.probe_cmd),
            "{} probe missing: {script}",
            t.name
        );
        assert!(
            script.contains(t.version_cmd),
            "{} version probe missing: {script}",
            t.name
        );
    }
    // Managed installs land under ~/.remotease — the probe must see them.
    assert!(script.contains(".remotease/node/bin"));
    assert!(script.contains(".remotease/npm/bin"));
    assert!(script.contains(".local/bin"));
}

#[test]
fn probe_statuses_parse_installed_absent_and_versionless() {
    let stdout = "claude-code\t2.1.5 (Claude Code)\ncodex\t\naider\t-\n";
    let statuses = core::probe_statuses(stdout);
    let find = |name: &str| statuses.iter().find(|s| s.name == name).unwrap();

    let claude = find("claude-code");
    assert!(claude.installed);
    assert_eq!(claude.version.as_deref(), Some("2.1.5 (Claude Code)"));

    let codex = find("codex");
    assert!(!codex.installed, "empty field means the probe failed");
    assert_eq!(codex.version, None);

    let aider = find("aider");
    assert!(aider.installed, "installed-but-unversioned probe");
    assert_eq!(aider.version, None);

    // A tool whose line never appears (truncated output) reports absent.
    let gemini = find("gemini-cli");
    assert!(!gemini.installed);
}

#[test]
fn install_script_for_npm_tool_ensures_managed_node() {
    let claude = core::tool("claude-code").unwrap();
    let script = core::install_script(claude);

    // The pinned node dist URL lands on the box — the download runs
    // there, never host-side.
    assert!(
        script.contains(&format!(
            "https://nodejs.org/dist/v{}/node-v{}-linux-",
            core::NODE_VERSION,
            core::NODE_VERSION
        )),
        "managed node tarball URL missing: {script}"
    );
    assert!(script.contains("uname -m"), "arch detection missing");
    assert!(script.contains("x64") && script.contains("arm64"));
    // npm global prefix is the managed dir, binaries in its bin/.
    assert!(script.contains(".remotease/npm"));
    assert!(script.contains("@anthropic-ai/claude-code"));
    // The script refuses a silent success: the binary must answer.
    assert!(script.contains("command -v claude"));
    // Both fetch tools are tried, like dev.setup's ladder.
    assert!(script.contains("curl -fsSL") && script.contains("wget -qO"));
    assert!(script.starts_with("set -euo pipefail"));
}

#[test]
fn install_script_persists_path_to_bashrc_and_profile() {
    let claude = core::tool("claude-code").unwrap();
    let script = core::install_script(claude);

    // A fresh interactive session sources .bashrc (non-login) or
    // .profile (login, the account's default here with no
    // .bash_profile/.bash_login) — the managed PATH must land in both
    // so `claude` resolves without its full path.
    for rc in ["$HOME/.bashrc", "$HOME/.profile"] {
        assert!(script.contains(rc), "{rc} missing: {script}");
    }
    // Idempotent: re-running install must not duplicate the line.
    assert!(
        script.contains("grep -qF"),
        "missing an already-present guard before appending: {script}"
    );
    assert!(
        script.contains(".remotease/node/bin:$HOME/.remotease/npm/bin:$HOME/.local/bin:$PATH"),
        "the persisted line must match PATH_PRELUDE verbatim: {script}"
    );
}

#[test]
fn install_script_prefers_bash_profile_over_profile_when_present() {
    let claude = core::tool("claude-code").unwrap();
    let script = core::install_script(claude);

    // Bash's login-shell startup reads the *first* of .bash_profile,
    // .bash_login, .profile that exists — writing only .profile is a
    // no-op on an account that already has a .bash_profile. The script
    // must pick whichever file bash will actually read.
    assert!(
        script.contains(".bash_profile") && script.contains(".bash_login"),
        "missing bash_profile/bash_login precedence check: {script}"
    );
}

#[test]
fn upgrade_script_uses_the_same_managed_prefix() {
    let codex = core::tool("codex").unwrap();
    let script = core::upgrade_script(codex);
    assert!(script.contains("@openai/codex@latest"));
    assert!(script.contains(".remotease/npm"));
    assert!(script.contains("command -v codex"));
}

#[test]
fn aider_install_needs_python_or_uv_and_never_touches_node() {
    let aider = core::tool("aider").unwrap();
    let script = core::install_script(aider);
    assert!(
        !script.contains("nodejs.org"),
        "aider is pip/uv — no node toolchain: {script}"
    );
    assert!(script.contains("uv tool install aider-chat"));
    assert!(script.contains("pip install --user"));
    assert!(script.contains("aider-chat"));
    assert!(script.contains("command -v aider"));
}

#[test]
fn remove_script_is_guarded_and_always_exits_zero() {
    let claude = core::tool("claude-code").unwrap();
    let script = core::remove_script(claude);
    assert!(
        !script.contains("set -e"),
        "teardown must be best-effort, not fail-fast: {script}"
    );
    assert!(script.contains("npm uninstall -g"));
    assert!(script.contains("@anthropic-ai/claude-code"));
    // A box whose toolchain vanished still loses the managed binary.
    assert!(script.contains("rm -f"));
    assert!(script.contains("exit 0"));
}

#[test]
fn op_input_parses_vps_and_tool() {
    let parsed = core::op_input(&json!({ "vps_id": 7, "tool": "codex" })).unwrap();
    assert_eq!(parsed.vps_id, 7);
    assert_eq!(parsed.tool.name, "codex");

    for bad in [
        json!({ "vps_id": 7 }),
        json!({ "vps_id": 7, "tool": 3 }),
        json!({ "tool": "codex" }),
        json!({ "vps_id": "7", "tool": "codex" }),
    ] {
        assert!(
            core::op_input(&bad).is_err(),
            "bad input must be rejected: {bad}"
        );
    }
    let err = core::op_input(&json!({ "vps_id": 7, "tool": "nope" })).unwrap_err();
    assert!(format!("{err:?}").contains("unknown tool"));
}

#[test]
fn record_persists_installed_tools_only() {
    let statuses = core::probe_statuses("claude-code\t2.1.5\ncodex\t\naider\t-\ngemini-cli\t\n");
    let record = core::record(7, &statuses);
    assert_eq!(record["vps_id"], json!(7));
    let tools = record["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2, "only installed tools persist: {record}");
    assert_eq!(tools[0]["name"], json!("claude-code"));
    assert_eq!(tools[0]["version"], json!("2.1.5"));
    assert_eq!(tools[1]["name"], json!("aider"));
    assert_eq!(tools[1]["version"], serde_json::Value::Null);
    assert!(record["probed_at"].as_str().is_some());
}

#[test]
fn record_after_probe_upserts_and_drops() {
    // Install merges into an existing row.
    let stored = json!({
        "vps_id": 7,
        "tools": [ { "name": "codex", "version": "0.4.0" } ],
        "probed_at": "1",
    });
    let merged = core::record_after_probe(Some(&stored), 7, "claude-code", true, Some("2.1.5"));
    let tools = merged["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert!(merged["probed_at"].as_str().unwrap() != "1");

    // Upgrade replaces the same tool's version, not a second row.
    let merged = core::record_after_probe(Some(&merged), 7, "codex", true, Some("0.5.0"));
    let tools = merged["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    let codex = tools.iter().find(|t| t["name"] == "codex").unwrap();
    assert_eq!(codex["version"], json!("0.5.0"));

    // Remove drops the tool when the re-probe finds it gone.
    let merged = core::record_after_probe(Some(&merged), 7, "codex", false, None);
    let tools = merged["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], json!("claude-code"));

    // A missing stored row starts from empty.
    let merged = core::record_after_probe(None, 7, "aider", true, None);
    assert_eq!(merged["tools"].as_array().unwrap().len(), 1);
}

#[test]
fn schemas_declare_the_wire_contract() {
    let (input, output) = core::schema::list();
    assert_eq!(input["required"], json!(["vps_id"]));
    assert!(output["properties"]["tools"].is_object());

    for (mk, cap) in [
        (
            core::schema::install as fn() -> (serde_json::Value, serde_json::Value),
            "clis.install",
        ),
        (core::schema::upgrade as fn() -> (_, _), "clis.upgrade"),
        (core::schema::remove as fn() -> (_, _), "clis.remove"),
    ] {
        let (input, output) = mk();
        assert_eq!(input["required"], json!(["vps_id", "tool"]), "{cap} schema");
        let tools = input["properties"]["tool"]["enum"].as_array().unwrap();
        assert_eq!(tools.len(), core::CATALOG.len(), "{cap} tool enum");
        assert!(output["properties"]["job_id"].is_object());
    }
}
