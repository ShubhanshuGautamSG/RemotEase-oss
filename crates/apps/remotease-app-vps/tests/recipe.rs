//! Task 9 acceptance (parser + render): the shipped `ubuntu-harden` recipe
//! loads deterministically, keeps `verify_new_login` strictly before
//! `lockout`, and shell-escapes every interpolated variable.

use remotease_recipes::{Recipe, Vars};

const RECIPE: &[u8] = include_bytes!("../recipes/ubuntu-harden.yml");

#[test]
fn recipe_loads_with_stable_checksum_and_required_order() {
    let recipe = Recipe::load(RECIPE).unwrap();
    let again = Recipe::load(RECIPE).unwrap();

    assert_eq!(recipe.name, "ubuntu-harden");
    assert!(!recipe.version.is_empty());

    // Checksum is a property of the file bytes: identical input, identical
    // checksum — this is what audit rows and drift detection pin to.
    assert_eq!(recipe.checksum, again.checksum);
    assert_eq!(recipe.checksum.len(), 64);
    assert!(recipe.checksum.chars().all(|c| c.is_ascii_hexdigit()));

    // Lockout rule (spec §8): new credentials must be verified from a second
    // connection before any step disables the old access path.
    let names: Vec<&str> = recipe.steps.iter().map(|s| s.name.as_str()).collect();
    let verify = names
        .iter()
        .position(|n| *n == "verify_new_login")
        .expect("recipe must contain verify_new_login");
    let lockout = names
        .iter()
        .position(|n| *n == "lockout")
        .expect("recipe must contain lockout");
    assert!(
        verify < lockout,
        "verify_new_login ({verify}) must run strictly before lockout ({lockout}): {names:?}"
    );

    // Every required step exists exactly once.
    for required in [
        "create_user",
        "install_pubkey",
        "ufw",
        "fail2ban",
        "unattended_upgrades",
        "verify_new_login",
        "lockout",
    ] {
        assert_eq!(
            names.iter().filter(|n| **n == required).count(),
            1,
            "missing or duplicated step {required}: {names:?}"
        );
    }

    // The lockout step is the recipe's destructive, approval-gated step.
    assert!(recipe.steps[lockout].destructive);
}

#[test]
fn render_interpolates_vars_and_shell_escapes_everything() {
    let recipe = Recipe::load(RECIPE).unwrap();
    let mut vars = Vars::new();
    vars.insert("name", "a'; rm -rf / #");
    vars.insert("user", "deploy");
    vars.insert("ssh_port", "22");
    vars.insert("pubkey", "ssh-ed25519 AAAAC3NzaCtestkey remotease");
    let rendered = recipe.render_for_exec(&vars, &Vars::new());

    let create_user = rendered
        .iter()
        .find(|s| s.name == "create_user")
        .expect("create_user step");

    // The hostile name must still appear — as inert, quoted data — and must
    // never reach the shell unquoted.
    assert!(
        create_user.run.contains("rm -rf"),
        "the hostile value should be present in the rendered command"
    );
    assert!(
        !unquoted(&create_user.run).contains("rm -rf"),
        "rm -rf reached the shell unquoted: {}",
        create_user.run
    );

    // Same guarantee on every rendered field of every step.
    for step in &rendered {
        for field in [
            Some(step.run.as_str()),
            step.check.as_deref(),
            step.verify.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            assert!(
                !unquoted(field).contains("rm -rf"),
                "unquoted hostile content in step {}: {field}",
                step.name
            );
        }
    }

    // Benign vars still interpolate.
    let mut vars = Vars::new();
    vars.insert("name", "my-box");
    vars.insert("user", "deploy");
    vars.insert("ssh_port", "2222");
    vars.insert("pubkey", "ssh-ed25519 AAAAC3NzaCtestkey remotease");
    let rendered = recipe.render_for_exec(&vars, &Vars::new());
    let ufw = rendered.iter().find(|s| s.name == "ufw").unwrap();
    assert!(
        ufw.run.contains("2222"),
        "ssh_port not rendered: {}",
        ufw.run
    );
    let install = rendered
        .iter()
        .find(|s| s.name == "install_pubkey")
        .unwrap();
    assert!(
        install.run.contains("AAAAC3NzaCtestkey"),
        "pubkey not rendered: {}",
        install.run
    );
}

/// The command with every single-quoted span removed. `shq` escapes embedded
/// `'` as `'\''` — close quote, backslash-escaped literal quote, reopen
/// quote — so a `\` outside quotes consumes the next character verbatim.
fn unquoted(cmd: &str) -> String {
    let mut out = String::new();
    let mut chars = cmd.chars();
    let mut in_quote = false;
    while let Some(c) = chars.next() {
        if in_quote {
            if c == '\'' {
                in_quote = false;
            }
        } else if c == '\\' {
            out.push(c);
            if let Some(escaped) = chars.next() {
                out.push(escaped);
            }
        } else if c == '\'' {
            in_quote = true;
        } else {
            out.push(c);
        }
    }
    out
}
