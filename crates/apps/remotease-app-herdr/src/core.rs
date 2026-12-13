//! The `herdr` app's pure core: generated remote script text, probe
//! parsing, input validation, and capability schemas. Nothing here
//! touches the registry, inventory, secrets, files, or the network, so
//! it compiles for wasm32-wasip1 and native alike.
//!
//! Scripts run on the box via `ssh.exec` (base64'd onto bash's stdin).
//! The herdr installer is downloaded **on the box**; neither the host
//! nor the guest ever fetches it.

use serde_json::{Value, json};

/// Where the installer is fetched from — overridable per call only
/// through the capability input being absent; never user-supplied, so a
/// caller cannot point a box at an arbitrary script.
pub const RELEASES_URL: &str = "https://releases.herdr.dev";

/// The remove job's approval gate — the checkpoint after which the
/// remote teardown runs.
pub const REMOVE_STEP: &str = "remove";

/// Binary herdr-core installs (and `hc`, its CLI, symlinks to it).
pub const CORE_BIN: &str = "herdr-core";

#[derive(Debug)]
pub enum CoreError {
    InvalidInput(String),
}

impl CoreError {
    pub fn invalid(msg: impl Into<String>) -> Self {
        Self::InvalidInput(msg.into())
    }
}

/// `(input, output)` JSON schemas per capability.
pub mod schema {
    use serde_json::{Value, json};

    fn user_prop() -> Value {
        json!({
            "type": "string",
            "pattern": "^[a-z_][a-z0-9_-]{0,31}$",
            "description": "OS user to run as — defaults to the box's orchestration identity when omitted."
        })
    }

    pub fn status() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "description": "Probe the box for herdr-core / hc and remember the observed state.",
                "properties": { "vps_id": { "type": "integer" }, "user": user_prop() },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "installed": { "type": "boolean" },
                    "version": { "type": ["string", "null"] },
                    "hc_available": { "type": "boolean" }
                },
                "required": ["vps_id", "installed", "version", "hc_available"]
            }),
        )
    }

    pub fn recorded() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "description": "Last observed herdr state per box, from the plugin's own store (no SSH).",
                "properties": { "vps_id": { "type": "integer" } },
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "boxes": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "vps_id": { "type": "integer" },
                                "installed": { "type": "boolean" },
                                "version": { "type": ["string", "null"] },
                                "hc_available": { "type": "boolean" },
                                "observed_at": { "type": "string" }
                            },
                            "required": ["vps_id", "installed"]
                        }
                    }
                },
                "required": ["boxes"]
            }),
        )
    }

    fn job_op(description: &str, with_version: bool) -> (Value, Value) {
        let mut props = json!({ "vps_id": { "type": "integer" }, "user": user_prop() });
        if with_version {
            props["version"] = json!({
                "type": "string",
                "pattern": "^[0-9]+\\.[0-9]+\\.[0-9]+([-.][0-9A-Za-z.]+)?$",
                "description": "Pin a herdr-core release (e.g. 0.2.0). Defaults to the latest."
            });
        }
        (
            json!({
                "type": "object",
                "description": description,
                "properties": props,
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": { "job_id": { "type": "integer" } },
                "required": ["job_id"]
            }),
        )
    }

    pub fn install() -> (Value, Value) {
        job_op(
            "Install herdr-core + hc on the box as a durable job (not approval-gated: it adds one user-space binary under ~/.local/bin). The installer verifies the release SHA256 itself.",
            true,
        )
    }

    pub fn upgrade() -> (Value, Value) {
        job_op(
            "Upgrade herdr-core on the box as a durable job. herdr swaps the binary in place so running terminals keep running.",
            true,
        )
    }

    pub fn remove() -> (Value, Value) {
        job_op(
            "Destructive: remove herdr-core and its hc link from the box. Runs as an approval-gated durable job parked at the `remove` step.",
            false,
        )
    }
}

// ── generated remote text ───────────────────────────────────────────

const PATH_PRELUDE: &str = r#"export PATH="$HOME/.local/bin:$PATH""#;

/// Same append-once pattern as the `clis` app: make `~/.local/bin`
/// resolvable in the next login/interactive session too.
fn persist_path_prelude() -> String {
    format!(
        "login_rc=\"$HOME/.profile\"\n\
         if [ -f \"$HOME/.bash_profile\" ]; then login_rc=\"$HOME/.bash_profile\"\n\
         elif [ -f \"$HOME/.bash_login\" ]; then login_rc=\"$HOME/.bash_login\"\n\
         fi\n\
         for rc in \"$HOME/.bashrc\" \"$login_rc\"; do\n\
         \x20 touch \"$rc\"\n\
         \x20 grep -qF '{PATH_PRELUDE}' \"$rc\" || printf '%s\\n' '{PATH_PRELUDE}' >> \"$rc\"\n\
         done"
    )
}

/// Probe protocol: `core\t<version|->` (empty field = absent) then
/// `hc\t<yes|no>`. Always exits 0 — absent is a verdict, not an error.
pub fn probe_script() -> String {
    format!(
        "set -u\n# remotease herdr.status — generated.\n{PATH_PRELUDE}\n\
         printf 'core\\t'\n\
         if command -v {CORE_BIN} >/dev/null 2>&1; then\n\
         \x20 _v=\"$({CORE_BIN} --version 2>/dev/null | head -n 1)\"; printf '%s\\n' \"${{_v:--}}\"\n\
         else\n\
         \x20 printf '\\n'\n\
         fi\n\
         printf 'hc\\t'\n\
         if command -v hc >/dev/null 2>&1; then printf 'yes\\n'; else printf 'no\\n'; fi\n"
    )
}

/// Install/upgrade script. The installer is downloaded to a temp file
/// first (never piped into `sh`, so a truncated download can't half-run),
/// then run with `HC_INSTALL_DIR=~/.local/bin`. herdr's own installer
/// checks the release tarball's SHA256 and swaps an existing core in
/// place; we then hard-verify the binary is on PATH.
pub fn install_script(verb: &str, version: Option<&str>) -> String {
    let pin = version
        .map(|v| format!("HC_VERSION='{v}' "))
        .unwrap_or_default();
    format!(
        "set -euo pipefail\n\
         # remotease herdr.{verb} — generated; safe to re-run.\n\
         {PATH_PRELUDE}\n\
         mkdir -p \"$HOME/.local/bin\"\n\
         TMP=\"$(mktemp -d)\"\n\
         trap 'rm -rf \"$TMP\"' EXIT\n\
         URL='{RELEASES_URL}/core/install.sh'\n\
         if command -v curl >/dev/null 2>&1 && curl -fsSL \"$URL\" -o \"$TMP/install.sh\"; then :\n\
         elif command -v wget >/dev/null 2>&1 && wget -qO \"$TMP/install.sh\" \"$URL\"; then :\n\
         else echo 'remotease-herdr: installer download failed (need curl or wget)' >&2; exit 1\n\
         fi\n\
         [ -s \"$TMP/install.sh\" ] || {{ echo 'remotease-herdr: empty installer' >&2; exit 1; }}\n\
         {pin}HC_INSTALL_DIR=\"$HOME/.local/bin\" sh \"$TMP/install.sh\"\n\
         if ! command -v {CORE_BIN} >/dev/null 2>&1; then\n\
         \x20 echo 'remotease-herdr: {CORE_BIN} is not on PATH after {verb}' >&2\n\
         \x20 exit 1\n\
         fi\n\
         {persist}\n\
         echo \"remotease-herdr: {verb} complete\"\n",
        persist = persist_path_prelude(),
    )
}

/// Teardown, run only past the approval gate. Removes `herdr-core` and
/// the `hc` link **only if** `hc` is our symlink (a window manager's own
/// `hc` must survive). Always exits 0.
pub fn remove_script() -> String {
    format!(
        "set -uo pipefail\n\
         # remotease herdr.remove — generated; runs only after job approval.\n\
         {PATH_PRELUDE}\n\
         BIN=\"$HOME/.local/bin\"\n\
         if [ -L \"$BIN/hc\" ] && [ \"$(readlink \"$BIN/hc\")\" = '{CORE_BIN}' ]; then rm -f \"$BIN/hc\"; fi\n\
         rm -f \"$BIN/{CORE_BIN}\" \"$BIN/{CORE_BIN}.new\"\n\
         echo 'remotease-herdr: removed; a running {CORE_BIN} process, if any, keeps running until stopped'\n\
         exit 0\n"
    )
}

// ── probe parsing ───────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub installed: bool,
    pub version: Option<String>,
    pub hc_available: bool,
}

pub fn parse_probe(stdout: &str) -> Status {
    let field = |key: &str| {
        let prefix = format!("{key}\t");
        stdout
            .lines()
            .find_map(|l| l.strip_prefix(&prefix))
            .map(str::trim)
    };
    let (installed, version) = match field("core") {
        None | Some("") => (false, None),
        Some("-") => (true, None),
        Some(v) => (true, Some(v.to_string())),
    };
    Status {
        installed,
        version,
        hc_available: field("hc") == Some("yes"),
    }
}

/// kv key for a box's remembered state.
pub fn kv_key(vps_id: i64) -> String {
    format!("box:{vps_id}")
}

pub fn record(vps_id: i64, s: &Status, observed_at: &str) -> Value {
    json!({
        "vps_id": vps_id,
        "installed": s.installed,
        "version": s.version,
        "hc_available": s.hc_available,
        "observed_at": observed_at,
    })
}

// ── input parsing ───────────────────────────────────────────────────

pub fn vps_id(input: &Value) -> Result<i64, CoreError> {
    input["vps_id"]
        .as_i64()
        .ok_or_else(|| CoreError::invalid("vps_id must be an integer"))
}

/// `X.Y.Z` with an optional `-pre`/`.build` tail of `[0-9A-Za-z.]` —
/// the only thing spliced into a script from a caller, so it is
/// validated here as well as by the schema.
pub fn valid_version(v: &str) -> bool {
    let (core, tail) = match v.find(['-', '+']) {
        Some(i) => (&v[..i], Some(&v[i + 1..])),
        None => (v, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        && tail.is_none_or(|t| {
            !t.is_empty() && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')
        })
}

pub fn user(input: &Value) -> Result<Option<String>, CoreError> {
    match input.get("user") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(u)) => {
            let ok = !u.is_empty()
                && u.len() <= 32
                && u.bytes().enumerate().all(|(i, b)| {
                    b.is_ascii_lowercase()
                        || b == b'_'
                        || (i > 0 && (b.is_ascii_digit() || b == b'-'))
                });
            if ok {
                Ok(Some(u.clone()))
            } else {
                Err(CoreError::invalid("invalid user"))
            }
        }
        Some(_) => Err(CoreError::invalid("user must be a string")),
    }
}

#[derive(Debug)]
pub struct OpInput {
    pub vps_id: i64,
    pub user: Option<String>,
    pub version: Option<String>,
}

pub fn op_input(input: &Value) -> Result<OpInput, CoreError> {
    let version = match input.get("version") {
        None | Some(Value::Null) => None,
        Some(Value::String(v)) if valid_version(v) => Some(v.clone()),
        Some(_) => return Err(CoreError::invalid("version must look like 1.2.3")),
    };
    Ok(OpInput {
        vps_id: vps_id(input)?,
        user: user(input)?,
        version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_parses_installed_absent_and_unversioned() {
        let s = parse_probe("core\therdr-core 0.2.0\nhc\tyes\n");
        assert_eq!(
            s,
            Status {
                installed: true,
                version: Some("herdr-core 0.2.0".into()),
                hc_available: true
            }
        );
        let s = parse_probe("core\t\nhc\tno\n");
        assert!(!s.installed && s.version.is_none() && !s.hc_available);
        let s = parse_probe("core\t-\nhc\tyes\n");
        assert!(s.installed && s.version.is_none());
        // truncated output reads as absent
        assert!(!parse_probe("").installed);
    }

    #[test]
    fn version_validation_rejects_shell_metacharacters() {
        for ok in ["0.2.0", "1.10.3", "1.0.0-rc.1", "1.0.0+build.5"] {
            assert!(valid_version(ok), "{ok}");
        }
        for bad in [
            "",
            "1.2",
            "1.2.3; rm -rf /",
            "1.2.3'",
            "$(x)",
            "1.2.3-",
            "a.b.c",
            "1.2.3 ",
        ] {
            assert!(!valid_version(bad), "{bad:?}");
        }
    }

    #[test]
    fn user_validation() {
        assert_eq!(user(&json!({})).unwrap(), None);
        assert_eq!(
            user(&json!({"user":"dev-1"})).unwrap().as_deref(),
            Some("dev-1")
        );
        for bad in ["", "Root", "-x", "a b", "a;b", "9lives"] {
            assert!(user(&json!({"user": bad})).is_err(), "{bad:?}");
        }
        assert!(user(&json!({"user": 5})).is_err());
    }

    #[test]
    fn install_script_pins_version_and_verifies() {
        let s = install_script("install", Some("0.2.0"));
        assert!(s.contains(
            "HC_VERSION='0.2.0' HC_INSTALL_DIR=\"$HOME/.local/bin\" sh \"$TMP/install.sh\""
        ));
        assert!(s.contains("https://releases.herdr.dev/core/install.sh"));
        assert!(s.contains("command -v herdr-core"));
        assert!(!s.contains("| sh"), "installer must not be piped into sh");
        let s = install_script("upgrade", None);
        assert!(!s.contains("HC_VERSION"));
    }

    #[test]
    fn remove_script_only_unlinks_our_hc() {
        let s = remove_script();
        assert!(s.contains("readlink"));
        assert!(s.contains("= 'herdr-core'"));
        assert!(s.trim_end().ends_with("exit 0"));
    }

    #[test]
    fn op_input_rejects_bad_version_and_missing_id() {
        assert!(op_input(&json!({"vps_id": 1, "version": "x"})).is_err());
        assert!(op_input(&json!({"version": "1.2.3"})).is_err());
        let ok = op_input(&json!({"vps_id": 3, "version": "1.2.3"})).unwrap();
        assert_eq!((ok.vps_id, ok.version.as_deref()), (3, Some("1.2.3")));
    }
}
