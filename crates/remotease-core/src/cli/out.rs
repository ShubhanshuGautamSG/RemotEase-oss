//! The output layer every command renders through — the contract from
//! the CLI spec: **data to stdout, chrome to stderr**. Tables, headers,
//! and kv blocks land on stdout; spinners, notes, hints, warnings, and
//! errors land on stderr so `remotease hosts list --json | jq` is never
//! contaminated.
//!
//! `-o json|yaml` serializes the command's payload with secret-bearing
//! fields redacted (`*token*`, `*password*`, `*secret*` names — refs and
//! public key material stay visible; they're not secret). `NO_COLOR`,
//! `--no-color`, `TERM=dumb`, and non-TTY output all degrade to plain
//! ASCII.

use std::io::IsTerminal;

use anyhow::Result;
use serde_json::Value;

use super::args::{GlobalArgs, OutputKind};
use super::theme::{Glyphs, glyphs};

/// How a command's payload is rendered.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Styled human output (tables, colored states).
    Table,
    Json,
    Yaml,
    /// Bare values — minimal decoration for scripts.
    Plain,
}

/// The one handle commands write through. Carries resolved output
/// policy: format, color, quiet, and the `-y` answer.
#[derive(Clone)]
pub struct Out {
    pub mode: Mode,
    pub color: bool,
    pub quiet: bool,
    pub yes: bool,
    /// `--local` — the dispatch stores it here so commands can resolve
    /// the transport without threading the flag through every call.
    pub local: bool,
    /// Unicode vs ASCII glyph set (already resolved against the tty).
    pub glyphs: Glyphs,
    /// stdout is a terminal — gates spinners, prompts, live redraw.
    pub tty_out: bool,
    /// stdin is a terminal — gates interactive prompts/wizards.
    pub tty_in: bool,
}

impl Out {
    /// Resolve `--json`/`-o`, `--no-color`/`NO_COLOR`, and tty-ness into
    /// the effective policy. `json` wins over `-o` when both are given.
    pub fn new(g: &GlobalArgs) -> Self {
        let tty_out = std::io::stdout().is_terminal();
        let tty_in = std::io::stdin().is_terminal();
        let mode = match (g.json, g.output) {
            (true, _) => Mode::Json,
            (false, Some(OutputKind::Json)) => Mode::Json,
            (false, Some(OutputKind::Yaml)) => Mode::Yaml,
            (false, Some(OutputKind::Plain)) => Mode::Plain,
            (false, Some(OutputKind::Table)) | (false, None) => Mode::Table,
        };
        let no_color_env = std::env::var_os("NO_COLOR").is_some()
            || std::env::var("TERM").is_ok_and(|t| t == "dumb");
        // Color only on a real terminal in human mode — never in
        // json/yaml/plain (they're for pipes).
        let color = tty_out && !g.no_color && !no_color_env && mode == Mode::Table;
        Self {
            mode,
            color,
            quiet: g.quiet,
            yes: g.yes,
            local: g.local,
            glyphs: glyphs(),
            tty_out,
            tty_in,
        }
    }

    /// Emit a command's data payload: `--json`/`--yaml` serialize it
    /// (redacted); otherwise `render` produces the human form.
    pub fn emit(&self, v: &Value, render: impl FnOnce(&Out, &Value)) {
        match self.mode {
            Mode::Json => {
                let redacted = redact(v);
                println!(
                    "{}",
                    serde_json::to_string_pretty(&redacted).unwrap_or_default()
                );
            }
            Mode::Yaml => {
                let redacted = redact(v);
                match serde_yaml::to_string(&redacted) {
                    Ok(y) => print!("{y}"),
                    Err(_) => println!(
                        "{}",
                        serde_json::to_string_pretty(&redacted).unwrap_or_default()
                    ),
                }
            }
            Mode::Table | Mode::Plain => render(self, v),
        }
    }

    /// A dim secondary note on stderr (suppressed by `-q`).
    pub fn note(&self, msg: impl AsRef<str>) {
        if self.quiet {
            return;
        }
        let g = self.glyphs;
        if self.color {
            eprintln!(
                "{}",
                owo_colors::OwoColorize::dimmed(&format_args!("{} {}", g.bullet, msg.as_ref()))
            );
        } else {
            eprintln!("{} {}", g.bullet, msg.as_ref());
        }
    }

    /// A headline step on stderr ("Submitting job…").
    pub fn step(&self, msg: impl AsRef<str>) {
        if self.quiet {
            return;
        }
        let g = self.glyphs;
        if self.color {
            use owo_colors::OwoColorize;
            eprintln!("{}", format!("{} {}", g.arrow, msg.as_ref()).cyan());
        } else {
            eprintln!("{} {}", g.arrow, msg.as_ref());
        }
    }

    /// A success line on stderr ("imported host #3").
    pub fn success(&self, msg: impl AsRef<str>) {
        if self.quiet {
            return;
        }
        let g = self.glyphs;
        if self.color {
            use owo_colors::OwoColorize;
            eprintln!("{}", format!("{} {}", g.ok, msg.as_ref()).green());
        } else {
            eprintln!("{} {}", g.ok, msg.as_ref());
        }
    }

    /// A warning on stderr — never suppressed: warnings are signal.
    pub fn warn(&self, msg: impl AsRef<str>) {
        let g = self.glyphs;
        if self.color {
            use owo_colors::OwoColorize;
            eprintln!("{}", format!("{} {}", g.warn, msg.as_ref()).yellow());
        } else {
            eprintln!("{} {}", g.warn, msg.as_ref());
        }
    }

    /// A hint line telling the user the next command to run.
    pub fn hint(&self, msg: impl AsRef<str>) {
        if self.quiet {
            return;
        }
        let g = self.glyphs;
        if self.color {
            use owo_colors::OwoColorize;
            eprintln!("{}", format!("{} {}", g.info, msg.as_ref()).blue());
        } else {
            eprintln!("{} {}", g.info, msg.as_ref());
        }
    }

    /// A spinner/progress bar on stderr. Hidden when not a TTY or `-q`
    /// — callers get a no-op bar either way.
    pub fn spinner(&self, msg: impl Into<String>) -> indicatif::ProgressBar {
        if self.quiet || !self.tty_out {
            return indicatif::ProgressBar::hidden();
        }
        let pb = indicatif::ProgressBar::new_spinner();
        pb.set_draw_target(indicatif::ProgressDrawTarget::stderr());
        pb.set_style(
            indicatif::ProgressStyle::with_template("{spinner} {msg}")
                .unwrap_or_else(|_| indicatif::ProgressStyle::default_spinner()),
        );
        pb.set_message(msg.into());
        pb.enable_steady_tick(std::time::Duration::from_millis(80));
        pb
    }

    /// A state word with its status color (`done` green, `failed` red…).
    /// Used for bare tokens inside rendered table cells.
    pub fn state_text(&self, state: &str) -> String {
        if !self.color {
            return state.to_string();
        }
        use owo_colors::OwoColorize;
        let s = state.to_string();
        match state {
            "done" | "hardened" | "reachable" | "running-ok" => format!("{}", s.green()),
            "failed" | "unreachable" | "destroyed" => format!("{}", s.red()),
            "running" | "hardening" | "provisioning" => format!("{}", s.cyan()),
            "awaiting" | "interrupted" => format!("{}", s.yellow()),
            _ => s,
        }
    }
}

/// Keys whose values are secret material. `*_ref` names hold opaque
/// SecretRefs (safe to show); public key material is public — its key
/// names simply contain no secret part.
const SECRET_KEY_PARTS: [&str; 6] = [
    "token",
    "password",
    "secret",
    "private_key",
    "passphrase",
    "api_key",
];
/// Keys that survive a secret-part match — only `*_ref` handles, which
/// hold opaque SecretRefs rather than material. Pubkey/fingerprint key
/// names contain no secret part at all, and a word like `public` must
/// not rescue `public_token` or `refresh_token`.
const SAFE_KEY_PARTS: [&str; 1] = ["_ref"];

/// Recursively replace secret-bearing values with `•••`. Conservative:
/// only key names clearly carrying material get redacted, so refs,
/// fingerprints, and pubkeys survive — they're the CLI's visible
/// handles, not secrets.
pub fn redact(v: &Value) -> Value {
    match v {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, val)| {
                    let kl = k.to_lowercase();
                    let secretish = SECRET_KEY_PARTS.iter().any(|p| kl.contains(p));
                    let safe = SAFE_KEY_PARTS.iter().any(|p| kl.contains(p));
                    // A container under a secret-ish key (`secrets: [{ref, kind}]`)
                    // holds metadata, not material: look inside it instead of
                    // blanking the whole list. Material is always a scalar.
                    let scalar = !matches!(val, Value::Array(_) | Value::Object(_));
                    if secretish && !safe && !val.is_null() && scalar {
                        (k.clone(), Value::String("•••".into()))
                    } else {
                        (k.clone(), redact(val))
                    }
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(redact).collect()),
        other => other.clone(),
    }
}

/// Strip the repeated `internal error:` / `vps N unreachable:` scaffolding
/// from a capability error and, for connection failures, name the most likely
/// cause. Mirrors `explainConnectionError` in `ui/src/connectionError.ts`.
pub fn plain_connection_error(raw: &str) -> (String, Option<&'static str>) {
    let mut text = raw.to_string();
    for prefix in ["internal error: ", "internal: ", "invalid input: "] {
        text = text.replace(prefix, "");
    }
    // "vps 7 unreachable: " / "vps 7 recorded but unreachable: "
    while let Some(i) = text.find("vps ") {
        let rest = &text[i + 4..];
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        let after = &rest[digits..];
        let tail = if let Some(t) = after.strip_prefix(" recorded but unreachable: ") {
            t
        } else if let Some(t) = after.strip_prefix(" unreachable: ") {
            t
        } else {
            break;
        };
        text = format!("{}{}", &text[..i], tail);
    }
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let l = text.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| l.contains(n));
    let cause = if has(&["connection refused", "os error 111"]) {
        Some(
            "Nothing is listening on that address and port: SSH is not running there, the port is wrong, or a firewall is refusing it.",
        )
    } else if has(&["timed out", "timeout", "os error 110"]) {
        Some(
            "The box did not answer: the IP is probably wrong, the box is off, or a firewall is silently dropping the traffic.",
        )
    } else if has(&["no route to host", "network is unreachable", "os error 113"]) {
        Some("There is no network path to that address: check the IP and your own connection.")
    } else if has(&["failed to lookup", "name or service not known"]) {
        Some("That host name could not be resolved: check the spelling, or use the IP address.")
    } else if has(&["key is encrypted", "passphrase"]) {
        Some("That key is passphrase-protected: enter its passphrase.")
    } else if has(&["authentication failed", "permission denied", "publickey"]) {
        Some(
            "The box rejected the login: the user, password or key is wrong. Cloud images usually log in as ubuntu, opc or ec2-user rather than root.",
        )
    } else if has(&["host key", "fingerprint"]) {
        Some(
            "The box presented a different host key than the one saved: it may have been rebuilt, or something is intercepting the connection.",
        )
    } else {
        None
    };
    (text, cause)
}

/// Render an error to stderr with the house style: a `✗` line plus,
/// for the errors users hit constantly, a one-line recovery hint.
/// The same `anyhow::Error` is returned so the caller can still bail.
pub fn report_error(err: &anyhow::Error) {
    let g = glyphs();
    let color = std::io::stderr().is_terminal()
        && std::env::var_os("NO_COLOR").is_none()
        && std::env::var("TERM").is_ok_and(|t| t != "dumb");
    let (msg, cause) = plain_connection_error(&format!("{err:#}"));
    if color {
        use owo_colors::OwoColorize;
        eprintln!("{}", format!("{} {msg}", g.fail).red());
    } else {
        eprintln!("{} {msg}", g.fail);
    }
    let lower = msg.to_lowercase();
    let hint = if let Some(cause) = cause {
        Some(cause)
    } else if lower.contains("serve") && lower.contains("answer") {
        Some(
            "start one with `remotease serve` in another terminal, or pass --local to run against the data dir directly",
        )
    } else if lower.contains("token") {
        Some(
            "the session token lives in <data-dir>/config.json — `remotease config path` shows where",
        )
    } else if lower.contains("not found") && lower.contains("job") {
        Some("`remotease jobs list --all` shows every job, including finished ones")
    } else {
        None
    };
    if let Some(h) = hint {
        let h = format!("{} {h}", g.info);
        if color {
            use owo_colors::OwoColorize;
            eprintln!("{}", h.blue());
        } else {
            eprintln!("{h}");
        }
    }
}

/// A field/key row block — `name    web1` — for single-object renders.
/// `plain` mode drops padding so scripts can `cut` it.
pub fn kv_block(out: &Out, fields: &[(&str, String)]) -> String {
    let width = fields.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    fields
        .iter()
        .map(|(k, v)| match out.mode {
            Mode::Plain => v.clone(),
            _ => {
                if out.color {
                    use owo_colors::OwoColorize;
                    format!("{:>width$}  {}", k.dimmed().to_string(), v, width = width)
                } else {
                    format!("{:>width$}  {}", k, v, width = width)
                }
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `path` may be `@file` — read JSON from disk; otherwise parse inline.
/// `-` reads stdin for piped inputs.
pub fn json_input(raw: Option<&str>) -> Result<Value> {
    let Some(raw) = raw else {
        return Ok(serde_json::json!({}));
    };
    let text = if let Some(path) = raw.strip_prefix('@') {
        std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("cannot read {path}: {e}"))?
    } else if raw == "-" {
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)
            .map_err(|e| anyhow::anyhow!("cannot read stdin: {e}"))?;
        buf
    } else {
        raw.to_string()
    };
    serde_json::from_str(&text).map_err(|e| anyhow::anyhow!("--input is not valid JSON: {e}"))
}

#[cfg(test)]
mod redact_tests {
    use super::redact;
    use serde_json::json;

    #[test]
    fn material_is_blanked_but_handles_and_public_keys_survive() {
        let v = json!({
            "session_token": "abc",
            "password": "hunter2",
            "api_key": "k",
            "private_key": "-----BEGIN-----",
            "passphrase": "p",
            "password_ref": "password:01X",
            "key_ref": "ssh_key:01X",
            "host_key_fp": "SHA256:abc",
            "ssh_pubkey": "ssh-ed25519 AAAA",
            "null_token": null,
        });
        let r = redact(&v);
        for k in [
            "session_token",
            "password",
            "api_key",
            "private_key",
            "passphrase",
        ] {
            assert_eq!(r[k], "•••", "{k}");
        }
        for k in ["password_ref", "key_ref", "host_key_fp", "ssh_pubkey"] {
            assert_eq!(r[k], v[k], "{k} is a handle, not material");
        }
        assert!(r["null_token"].is_null());
    }

    /// `secrets: [{ref, kind}]` is a list of handles under a key whose name
    /// happens to contain "secret": redact what is inside, not the list.
    #[test]
    fn a_container_under_a_secretish_key_is_searched_not_blanked() {
        let v = json!({
            "secrets": [{"ref": "ssh_key:01X", "kind": "ssh_key", "password": "leak"}],
            "tokens": {"count": 2, "token": "leak"},
        });
        let r = redact(&v);
        assert_eq!(r["secrets"][0]["ref"], "ssh_key:01X");
        assert_eq!(r["secrets"][0]["kind"], "ssh_key");
        assert_eq!(
            r["secrets"][0]["password"], "•••",
            "material inside is still blanked"
        );
        assert_eq!(r["tokens"]["count"], 2);
        assert_eq!(r["tokens"]["token"], "•••");
    }
}

#[cfg(test)]
mod plain_error_tests {
    use super::plain_connection_error;

    #[test]
    fn strips_scaffolding_and_names_the_cause() {
        let (msg, cause) = plain_connection_error(
            "internal: internal error: vps 1 recorded but unreachable: ssh transport error: Connection refused (os error 111)",
        );
        assert_eq!(
            msg,
            "ssh transport error: Connection refused (os error 111)"
        );
        assert!(cause.unwrap().contains("Nothing is listening"));
    }

    #[test]
    fn recognises_auth_timeout_and_unknown() {
        assert!(
            plain_connection_error("ssh authentication failed for user root")
                .1
                .unwrap()
                .contains("rejected the login")
        );
        assert!(
            plain_connection_error("connect timed out")
                .1
                .unwrap()
                .contains("did not answer")
        );
        assert!(plain_connection_error("something else").1.is_none());
        assert_eq!(plain_connection_error("something else").0, "something else");
    }
}
