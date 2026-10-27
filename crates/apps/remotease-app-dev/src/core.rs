//! The `dev` app's pure core: the pinned code-server release spec,
//! generated remote script text (install / systemd unit / uninstall /
//! verify), status parsing, input validation, and the capability
//! schemas.
//!
//! Two shells share this module verbatim — the in-tree capabilities
//! (async [`remotease_registry::Capability`] impls that reroute every
//! platform touch through the registry's `ssh.*`/`inventory.*`/
//! `vps.profile.*` primitives) and the wasm32-wasip1 guest
//! (`PluginCapability` impls in `src/bin/dev_plugin.rs` driving the same
//! primitives via `cap_call`). Nothing here touches the registry,
//! inventory, secrets, files, or the network, so it compiles cleanly on
//! both targets.

use serde_json::{Value, json};

/// The code-server release `dev.setup` installs by default — pinned to
/// a release at least a week old when chosen (v4.138.0 shipped
/// 2026-09-19). Bump deliberately, never "latest": the URL the box
/// downloads is generated from this constant, and a moving target would
/// break `install_script`'s goldens.
pub const CODE_SERVER_VERSION: &str = "4.138.0";

/// The loopback port code-server binds on the box. It is reachable only
/// through the managed SSH local forward — never a public listener.
pub const REMOTE_PORT: u16 = 8080;

/// The `dev.uninstall` job's approval gate — the checkpoint after which
/// remote files and processes are removed. `UninstallJob`'s
/// `destructive_steps` and the wasm twin's manifest `gated_steps` both
/// name it.
pub const UNINSTALL_STEP: &str = "uninstall";

/// Errors the pure core reports. Each shell maps the variants onto its
/// own error type (`CapabilityError`/`GuestError`) one-to-one, so the
/// wire codes are identical whichever side produced the failure.
#[derive(Debug)]
pub enum CoreError {
    InvalidInput(String),
    NotFound(String),
    Internal(String),
}

impl CoreError {
    pub fn invalid(msg: impl Into<String>) -> Self {
        Self::InvalidInput(msg.into())
    }
}

/// `(input, output)` JSON schemas per capability — both shells declare
/// the identical wire contract by construction.
pub mod schema {
    use serde_json::{Value, json};

    pub fn setup() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "description": "Installs code-server on the box as a durable job (not approval-gated — it installs software the caller asked for and destroys nothing).",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "workspace": {
                        "type": "string",
                        "description": "Optional remote workspace path used later by dev.open / dev.remote_ssh."
                    },
                    "release_url": {
                        "type": "string",
                        "description": "(advanced) Override the code-server tarball URL — test/diagnostic use. Must be https: and end in .tar.gz; file: (a tarball already staged on the box) is additionally accepted only when the platform runs with REMOTEASE_DEV_ALLOW_FILE_RELEASE_URL=1 — a test-rig escape hatch, off by default."
                    },
                    "user": {
                        "type": "string",
                        "pattern": "^[a-z_][a-z0-9_-]{0,31}$",
                        "description": "OS user to run as — defaults to the box's orchestration identity when omitted. Falls back to sudo -u <user> when that user has no own SSH credential configured."
                    }
                },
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

    pub fn status() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" }
                },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "install": { "type": ["object", "null"] },
                    "running": { "type": "boolean" },
                    "listening": { "type": "boolean" },
                    "forward": { "type": ["object", "null"] }
                },
                "required": ["install", "running", "listening", "forward"]
            }),
        )
    }

    pub fn open() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "workspace": { "type": "string" }
                },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string" },
                    "local_port": { "type": "integer" }
                },
                "required": ["url", "local_port"]
            }),
        )
    }

    pub fn close() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" }
                },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": { "stopped": { "type": "integer" } },
                "required": ["stopped"]
            }),
        )
    }

    pub fn remote_ssh() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "workspace": { "type": "string" }
                },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "alias": { "type": "string" },
                    "url": { "type": "string" }
                },
                "required": ["alias", "url"]
            }),
        )
    }

    pub fn uninstall() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "description": "Destructive: removes code-server, its systemd unit or nohup supervisor, and the install record from the box. Runs as an approval-gated durable job parked at the `uninstall` step before any remote removal.",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "user": {
                        "type": "string",
                        "pattern": "^[a-z_][a-z0-9_-]{0,31}$",
                        "description": "OS user to run as — defaults to the box's orchestration identity when omitted. Falls back to sudo -u <user> when that user has no own SSH credential configured."
                    }
                },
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
}

// ── release ─────────────────────────────────────────────────────────

/// Which code-server build a box needs — `uname -m` mapped onto the
/// release asset arch.
#[derive(Debug)]
pub struct ReleaseSpec {
    pub version: String,
    pub arch: String,
}

/// `https://github.com/coder/code-server/releases/download/v<v>/code-server-<v>-linux-<amd64|arm64>.tar.gz`
pub fn release_url(spec: &ReleaseSpec) -> String {
    format!(
        "https://github.com/coder/code-server/releases/download/v{v}/code-server-{v}-linux-{a}.tar.gz",
        v = spec.version,
        a = spec.arch,
    )
}

/// What a `release_url` actually names — the `version` an install
/// record carries. `code-server-<v>-linux-<arch>.tar.gz` yields `<v>`;
/// any other tarball records its own file name — an override may not
/// be a versioned release at all, and the row must describe what was
/// installed, never the pinned default.
pub fn release_version(url: &str) -> &str {
    let base = url.rsplit('/').next().unwrap_or(url);
    if let Some(rest) = base.strip_prefix("code-server-")
        && let Some((ver, tail)) = rest.split_once("-linux-")
        && !ver.is_empty()
        && !tail.is_empty()
    {
        return ver;
    }
    base
}

/// `uname -m` → release arch. Only the two arches code-server publishes
/// Linux tarballs for are supported.
pub fn detect_arch(uname_m: &str) -> Result<&'static str, CoreError> {
    match uname_m.trim() {
        "x86_64" => Ok("amd64"),
        "aarch64" => Ok("arm64"),
        other => Err(CoreError::invalid(format!(
            "unsupported box architecture {other:?} — code-server ships linux-amd64/arm64 only"
        ))),
    }
}

// ── generated remote text ───────────────────────────────────────────

/// The systemd unit for the managed service. `ExecStart` carries a
/// literal `$HOME` on purpose: [`install_script`] writes the unit via
/// an *unquoted* heredoc, so the remote shell resolves `$HOME` to the
/// ssh user's home — the same user `User=` runs the service as. (`%h`
/// would resolve to the *system manager's* home — root — not `User=`'s,
/// so it is deliberately not used.)
///
/// `user` is the unit's `User=` field. Callers pass a literal username
/// or — as `install_script` does — the `$DEV_USER` token the remote
/// script resolves to `$(id -un)` before the heredoc runs.
pub fn unit_file(user: &str, remote_port: u16) -> String {
    format!(
        "\
[Unit]
Description=Remotease code-server (dev app; reinstall via dev.setup)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User={user}
ExecStart=$HOME/.local/bin/code-server --bind-addr 127.0.0.1:{remote_port} --auth none
Restart=on-failure
RestartSec=3

[Install]
WantedBy=multi-user.target
"
    )
}

/// The full install script `dev.setup` runs on the box via `ssh.exec`.
/// Downloads the pinned tarball *on the VPS* (never host-side), lays it
/// under `~/.local`, then starts code-server under a system systemd
/// unit when systemd + (root | `sudo -n`) are available, falling back
/// to a `nohup` + pidfile supervisor otherwise.
///
/// `release_url` is validated here — `https:`/`file:` + `.tar.gz` and
/// no characters that could break its single-quoted embedding — because
/// this is a pub API: trusting every caller to have run [`setup_input`]
/// first would let a quote smuggle shell through. `remote_port` is a
/// `u16`, so nothing else caller-derived reaches the remote shell.
pub fn install_script(release_url: &str, remote_port: u16) -> Result<String, CoreError> {
    check_release_url(release_url, "release_url")?;
    // The unit is generated with the `$DEV_USER` token: the remote
    // script resolves it to `$(id -un)` and the unquoted UNIT_EOF
    // heredoc expands it (and `$HOME`) as it writes the unit file.
    let unit = unit_file("$DEV_USER", remote_port);
    Ok(format!(
        r#"set -euo pipefail

# remotease dev.setup — generated; safe to re-run.
RELEASE_URL='{release_url}'
REMOTE_PORT={remote_port}
LIB_DIR="$HOME/.local/lib"
BIN_DIR="$HOME/.local/bin"
RUN_DIR="$HOME/.local/share/remotease-dev"
UNIT="remotease-code-server.service"
UNIT_PATH="/etc/systemd/system/$UNIT"
PID_FILE="$RUN_DIR/code-server.pid"
LOG_FILE="$RUN_DIR/code-server.log"
mkdir -p "$LIB_DIR" "$BIN_DIR" "$RUN_DIR"

# Download runs on the box as the ssh user — curl primary; a failed
# curl (not just an absent one) retries through wget before giving up.
TARBALL="$RUN_DIR/code-server.tar.gz"
rm -f "$TARBALL"
DOWNLOADED=0
if command -v curl >/dev/null 2>&1 && curl -fsSL "$RELEASE_URL" -o "$TARBALL"; then
  DOWNLOADED=1
elif command -v wget >/dev/null 2>&1 && wget -qO "$TARBALL" "$RELEASE_URL"; then
  DOWNLOADED=1
fi
if [ "$DOWNLOADED" -eq 0 ]; then
  echo "remotease-dev: download failed (need curl or wget)" >&2
  exit 1
fi

# Discover the tarball's top dir (code-server-<ver>-linux-<arch>) rather
# than guessing it — a release_url override may name it differently.
# The consumer must read tar's whole stream: `head -n1` exits after one
# line, tar takes SIGPIPE, and pipefail reports 141 — `set -e` would
# kill this script before extraction on any real tarball.
TOP="$(tar -tzf "$TARBALL" | awk -F/ 'NR == 1 {{print $1}}')"
if [ -z "$TOP" ]; then
  echo "remotease-dev: tarball has no top-level directory" >&2
  exit 1
fi
# The discovered name feeds `rm -rf` below — reject `.`/`..`, slashes,
# leading dashes, and whitespace so a hostile tarball can't wander out
# of $LIB_DIR or be parsed as rm options.
case "$TOP" in
  .|..|*/*|-*|*[[:space:]]*)
    echo "remotease-dev: unsafe tarball top-level name '$TOP'" >&2
    exit 1
    ;;
esac
rm -rf -- "$LIB_DIR/$TOP"
tar -xzf "$TARBALL" -C "$LIB_DIR"
rm -f "$TARBALL"
# A non-code-server tarball (e.g. via a release_url override) must fail
# here — not leave a dangling symlink behind while claiming success.
if [ ! -e "$LIB_DIR/$TOP/bin/code-server" ]; then
  echo "remotease-dev: no bin/code-server under '$TOP' — not a code-server tarball?" >&2
  exit 1
fi
ln -sfn "$LIB_DIR/$TOP/bin/code-server" "$BIN_DIR/code-server"

# Privilege ladder: root writes the unit directly; non-root needs
# passwordless sudo. Boxes without either (or without systemd) fall
# back to nohup — `systemctl --user` is avoided deliberately: it fails
# over SSH without a lingering logind session.
DEV_USER="$(id -un)"
SUDO=""
if [ "$(id -u)" -ne 0 ]; then
  if sudo -n true 2>/dev/null; then
    SUDO="sudo -n"
  fi
fi

if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
  if [ "$(id -u)" -eq 0 ] || [ -n "$SUDO" ]; then
    $SUDO tee "$UNIT_PATH" >/dev/null <<UNIT_EOF
{unit}UNIT_EOF
    $SUDO systemctl daemon-reload
    # `enable` + `restart`, never enable-with-start: `start` is a no-op
    # on an already-active unit, so a reinstall would keep serving the
    # old release while the inventory row records the new one.
    $SUDO systemctl enable "$UNIT"
    $SUDO systemctl restart "$UNIT"
  else
    DEV_NOHUP=1
  fi
else
  DEV_NOHUP=1
fi

if [ "${{DEV_NOHUP:-0}}" -eq 1 ]; then
  cat > "$RUN_DIR/run-code-server.sh" <<'RUN_EOF'
#!/bin/sh
exec "$HOME/.local/bin/code-server" --bind-addr 127.0.0.1:{remote_port} --auth none
RUN_EOF
  chmod +x "$RUN_DIR/run-code-server.sh"
  if [ -f "$PID_FILE" ]; then
    kill "$(cat "$PID_FILE")" 2>/dev/null || true
  fi
  nohup "$RUN_DIR/run-code-server.sh" >>"$LOG_FILE" 2>&1 &
  echo $! > "$PID_FILE"
  echo "remotease-dev: code-server started via nohup (pid $(cat "$PID_FILE"))"
else
  echo "remotease-dev: code-server started via systemd ($UNIT)"
fi

# The row records this release — prove what serves the port actually
# came from it. On a reinstall a stale daemon answering on the port
# would otherwise sail through verification while running old code. A
# process qualifies when its binary lives under the release dir (the
# node child) or an argv entry does — a wrapper script's argv carries
# its own path through the `bin/code-server` symlink, which readlink
# resolves into the release.
#
# The daemon was only just launched (nohup/systemd return before the
# exec lands), so poll for a few seconds instead of checking once: a
# single pgrep on a loaded box can run between fork and exec.
RUNNING_NEW=0
for _try in $(seq 1 50); do
  for p in $(pgrep -f '[c]ode-server.*:{remote_port}([^0-9]|$)' || true); do
    case "$(readlink -f "/proc/$p/exe" 2>/dev/null)" in
      "$LIB_DIR/$TOP"*) RUNNING_NEW=1 ;;
    esac
    [ "$RUNNING_NEW" -eq 1 ] && break
    while IFS= read -r a; do
      case "$a" in
        *"$TOP"*) RUNNING_NEW=1 ;;
        /*)
          case "$(readlink -f "$a" 2>/dev/null)" in
            "$LIB_DIR/$TOP"*) RUNNING_NEW=1 ;;
          esac
          ;;
      esac
    done < <(tr '\0' '\n' < "/proc/$p/cmdline" 2>/dev/null)
  done
  [ "$RUNNING_NEW" -eq 1 ] && break
  sleep 0.2 2>/dev/null || sleep 1
done
if [ "$RUNNING_NEW" -ne 1 ]; then
  echo "remotease-dev: no code-server process running release '$TOP'" >&2
  exit 1
fi
echo "remotease-dev: install complete — 127.0.0.1:$REMOTE_PORT"
# The release dir the record stores verbatim — a failed *re*install's
# failure path verifies this exact dir still serves the port before it
# preserves a prior `installed` row.
echo "remotease-dev: release-dir=$TOP"
"#
    ))
}

/// The `release-dir` marker line `install_script` emits on success —
/// `None` when the script's stdout carries none (older generated
/// scripts, or stdout a custom `ssh.exec` transport truncated).
pub fn parse_release_dir(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .find_map(|l| l.strip_prefix("remotease-dev: release-dir="))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// The failed-reinstall check: exit 0 iff a code-server process bound
/// to `remote_port` provably runs the recorded `release_dir` — its exe
/// or an argv entry resolves under `$HOME/.local/lib/<release_dir>`,
/// the same shape `install_script`'s own RUNNING_NEW check uses. Any
/// other outcome (no process, process running another release, or the
/// release dir deleted by the failed attempt) exits nonzero.
///
/// `release_dir` is interpolated into remote shell — it must match the
/// charset `install_script`'s TOP validation already enforces
/// (alphanumerics, `.`, `-`, `_`), never quotes/whitespace/separators.
pub fn verify_release_cmd(remote_port: u16, release_dir: &str) -> Result<String, CoreError> {
    if release_dir.is_empty()
        || release_dir.len() > 128
        || !release_dir
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err(CoreError::invalid(format!(
            "release_dir {release_dir:?} is not a safe directory name"
        )));
    }
    Ok(format!(
        "FOUND=0\n\
         for p in $(pgrep -f '[c]ode-server.*:{remote_port}([^0-9]|$)' || true); do\n\
         \x20 case \"$(readlink -f \"/proc/$p/exe\" 2>/dev/null)\" in\n\
         \x20   \"$HOME/.local/lib/{release_dir}\"|\"$HOME/.local/lib/{release_dir}/\"*) FOUND=1 ;;\n\
         \x20 esac\n\
         \x20 [ \"$FOUND\" -eq 1 ] && break\n\
         \x20 while IFS= read -r a; do\n\
         \x20   case \"$a\" in *{release_dir}*) FOUND=1 ;; esac\n\
         \x20 done < <(tr '\\0' '\\n' < \"/proc/$p/cmdline\" 2>/dev/null)\n\
         \x20 [ \"$FOUND\" -eq 1 ] && break\n\
         done\n\
         [ \"$FOUND\" -eq 1 ]"
    ))
}

/// The teardown script `dev.uninstall` runs past its approval gate.
/// No `set -e` — every step is attempted and reported — but the script
/// is not a liar: when a removal it was asked to perform fails, it
/// exits nonzero so the job keeps the install row rather than erasing
/// the record of state that still exists on the box.
pub fn uninstall_script(remote_port: u16) -> String {
    format!(
        r#"set -uo pipefail

# remotease dev.uninstall — generated; runs only after job approval.
UNIT="remotease-code-server.service"
UNIT_PATH="/etc/systemd/system/$UNIT"
BIN_DIR="$HOME/.local/bin"
RUN_DIR="$HOME/.local/share/remotease-dev"
PID_FILE="$RUN_DIR/code-server.pid"
REMOVED=""
FAILED=0
note() {{ REMOVED="${{REMOVED:+$REMOVED, }}$1"; }}

SUDO=""
if [ "$(id -u)" -ne 0 ] && sudo -n true 2>/dev/null; then
  SUDO="sudo -n"
fi

# systemd unit: stop/disable only when present, then remove the file.
# A stop or file removal that fails means managed state survives —
# that is a failure verdict, not a shrug.
if command -v systemctl >/dev/null 2>&1 && [ -f "$UNIT_PATH" ]; then
  $SUDO systemctl stop "$UNIT" 2>/dev/null && note "service stopped" || FAILED=1
  $SUDO systemctl disable "$UNIT" 2>/dev/null || true
fi
if [ -f "$UNIT_PATH" ]; then
  $SUDO rm -f "$UNIT_PATH" && note "unit file" || FAILED=1
fi
if command -v systemctl >/dev/null 2>&1; then
  $SUDO systemctl daemon-reload 2>/dev/null || true
fi

# nohup supervisor: kill the recorded pid — but only when its argv is
# still our code-server. A dead supervisor's pid gets recycled by the
# kernel; signalling an unrelated process that reused the number is
# the failure mode this check exists for.
if [ -f "$PID_FILE" ]; then
  PID="$(cat "$PID_FILE")"
  PID_ARGS="$(ps -p "$PID" -o args= 2>/dev/null || true)"
  case "$PID_ARGS" in
    *code-server*.local*|*.local*code-server*)
      kill "$PID" 2>/dev/null && note "pid $PID" || FAILED=1
      ;;
  esac
fi
if command -v pkill >/dev/null 2>&1; then
  # `[.]local` — bracketed like verify_cmd's self-exclusion: were this
  # script ever run through an `sh -c` wrapper, an unbracketed pattern
  # would match the wrapper's own argv and pkill would kill it mid-run.
  # `:<port>` + a non-digit/end boundary keeps the pattern from killing
  # a code-server bound to :18080, :80801, and the like. Best-effort:
  # pkill's no-match exit 1 is not a teardown failure.
  pkill -f '[.]local/lib/code-server.*:{remote_port}([^0-9]|$)' 2>/dev/null && note "stray processes" || true
fi

# Install dir(s), cli symlink, run dir — glob-safe loop so an unmatched
# `code-server-*` never feeds rm a literal star.
for d in "$HOME"/.local/lib/code-server-*; do
  if [ -e "$d" ]; then
    rm -rf "$d" && note "lib $(basename "$d")" || FAILED=1
  fi
done
if [ -e "$BIN_DIR/code-server" ] || [ -L "$BIN_DIR/code-server" ]; then
  rm -f "$BIN_DIR/code-server" && note "bin symlink" || FAILED=1
fi
if [ -d "$RUN_DIR" ]; then
  rm -rf "$RUN_DIR" && note "run dir" || FAILED=1
fi

if [ "$FAILED" -ne 0 ]; then
  echo "remotease-dev: uninstall INCOMPLETE — managed state remains (removed: ${{REMOVED:-nothing}})" >&2
  exit 1
fi
echo "remotease-dev: uninstall complete — removed: ${{REMOVED:-nothing}}"
exit 0
"#
    )
}

/// The remote probe `dev.status`/`dev.setup` run after install:
/// `pgrep` is the hard check (stdout = the pid list, empty = not
/// running); the `healthz` curl is best-effort — a fresh box may still
/// be booting the service, so its verdict is carried by the command's
/// exit code (0 = listening) for the caller to log, not fail on.
pub fn verify_cmd(remote_port: u16) -> String {
    // `[c]ode-server` is deliberate: this command travels through a
    // remote `sh -c` whose argv contains the pattern itself, so an
    // unbracketed `code-server.*` would self-match the wrapper and
    // pgrep would report a pid whether code-server runs or not.
    // `:{port}` + a non-digit/end boundary anchors the match — a bare
    // `.*8080` also matches a code-server bound to :18080 or :80801.
    format!(
        "pgrep -f '[c]ode-server.*:{remote_port}([^0-9]|$)'; \
         curl -sf -o /dev/null http://127.0.0.1:{remote_port}/healthz"
    )
}

/// What a probe found on the box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevStatus {
    /// `pgrep` found a code-server process bound to our port.
    pub running: bool,
    /// The loopback `/healthz` answered — informational only.
    pub listening: bool,
}

/// `pgrep_out` is the `verify_cmd` stdout (pgrep's pid list — empty
/// means nothing matched); `curl_ok` is whether the trailing healthz
/// probe exited 0.
pub fn status_parse(pgrep_out: &str, curl_ok: bool) -> DevStatus {
    DevStatus {
        running: !pgrep_out.trim().is_empty(),
        listening: curl_ok,
    }
}

// ── input parsing ───────────────────────────────────────────────────

/// Wrap a generated script in the single-line command `ssh.exec` sends
/// the box: the script crosses as a base64 *payload* piped to `bash`'s
/// stdin, never as text the remote shell parses — so newlines, quotes,
/// and `$` inside it can never break out or be re-interpreted, and the
/// transport needs no quoting analysis of the script itself.
pub fn script_cmd(script: &str) -> String {
    use base64::Engine as _;
    let payload = base64::engine::general_purpose::STANDARD.encode(script.as_bytes());
    format!("echo '{payload}' | base64 -d | bash -s")
}

/// The `inventory.dev.set` payload both shells write at job outcome.
/// `version` is what was actually installed — [`CODE_SERVER_VERSION`]
/// for the pinned release, [`release_version`] of the override URL
/// otherwise. `installed_at` is unix-seconds text, matching the
/// inventory's other TEXT timestamps.
pub fn install_record(
    vps_id: i64,
    workspace: Option<&str>,
    status: &str,
    version: &str,
    release_dir: Option<&str>,
) -> Value {
    json!({
        "vps_id": vps_id,
        "flavor": "code-server",
        "version": version,
        "release_dir": release_dir,
        "remote_port": REMOTE_PORT,
        "workspace": workspace,
        "status": status,
        "installed_at": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .to_string(),
    })
}

/// `input["vps_id"]` as a required integer — shared by `dev.status`,
/// `dev.close`, and the parsers below.
pub fn vps_id(input: &Value) -> Result<i64, CoreError> {
    input["vps_id"]
        .as_i64()
        .ok_or_else(|| CoreError::invalid("vps_id must be an integer"))
}

// ── caller-facing URLs ──────────────────────────────────────────────

/// Percent-encode for a query value: every byte outside RFC 3986
/// unreserved (`[A-Za-z0-9._~-]`) becomes `%XX`. The workspace charset
/// already confines input to that set, but the value lands inside a URL
/// whether it came from the caller or a stored install row, so it is
/// encoded unconditionally — `/` becomes `%2F`, and nothing can smuggle
/// a second `?`/`&`/`#` into the link.
pub fn urlencode(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for b in v.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The `dev.open` reply URL: `http://127.0.0.1:<L>/`, plus
/// `?folder=<workspace>` (percent-encoded) when a workspace is known.
/// Loopback-only by construction — the port is the managed forward's
/// local bind, never a public address.
pub fn open_url(local_port: u16, workspace: Option<&str>) -> String {
    match workspace {
        Some(w) => format!("http://127.0.0.1:{local_port}/?folder={}", urlencode(w)),
        None => format!("http://127.0.0.1:{local_port}/"),
    }
}

/// The `dev.remote_ssh` deep link: `vscode://vscode-remote/ssh-remote+<alias>`,
/// plus `/<workspace>` when given. The suffix goes in verbatim — a
/// leading `/` is normalized so the path never doubles — so the caller
/// must hand it only workspace text that already passed
/// [`check_workspace`] rules (caller input via [`opt_workspace`], a
/// stored row via [`row_workspace`]); anything else lands raw in the
/// URI path.
pub fn remote_ssh_url(alias: &str, workspace: Option<&str>) -> String {
    let base = format!("vscode://vscode-remote/ssh-remote+{alias}");
    match workspace {
        Some(w) => format!("{base}/{}", w.trim_start_matches('/')),
        None => base,
    }
}

/// Upper bound on a workspace path — it travels in a `?folder=` URL
/// param and a `vscode://` deep link, so unbounded input is not welcome.
const MAX_WORKSPACE_LEN: usize = 256;

/// The workspace rules shared by caller input and stored install rows:
/// letters, digits, and `/._-~`, 1..=[`MAX_WORKSPACE_LEN`], no `..`
/// segments — the value lands inside URLs and a plugin could one day
/// feed it to a command, so unsafe text is rejected rather than escaped.
fn check_workspace(v: &str, field: &str) -> Result<(), CoreError> {
    if v.is_empty() || v.chars().count() > MAX_WORKSPACE_LEN {
        return Err(CoreError::invalid(format!(
            "{field} must be 1..{MAX_WORKSPACE_LEN} chars"
        )));
    }
    if !v
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '~'))
    {
        return Err(CoreError::invalid(format!(
            "{field} may contain only [A-Za-z0-9/._~-]"
        )));
    }
    if v.split('/').any(|seg| seg == "..") {
        return Err(CoreError::invalid(format!(
            "{field} must not contain '..' segments"
        )));
    }
    Ok(())
}

/// `input[field]` as an optional remote workspace path, validated by
/// [`check_workspace`].
fn opt_workspace(input: &Value, field: &str) -> Result<Option<String>, CoreError> {
    let v = match input.get(field) {
        None | Some(Value::Null) => return Ok(None),
        Some(v) => v
            .as_str()
            .ok_or_else(|| CoreError::invalid(format!("{field} must be a string")))?,
    };
    check_workspace(v, field)?;
    Ok(Some(v.to_string()))
}

/// An install row's stored `workspace`, re-validated before it reaches
/// a caller-facing URL. `inventory.dev.set` is a whole-record store —
/// it applies no charset check — so a row can carry text `dev.setup`'s
/// own input parser would have rejected. An unsafe stored value is
/// dropped (treated as absent): the caps reading it still answer
/// rather than failing on data they did not write.
pub fn row_workspace(install: &Value) -> Option<String> {
    let w = install["workspace"].as_str()?;
    check_workspace(w, "workspace").ok()?;
    Some(w.to_string())
}

/// Opt-in env var enabling `file:` release URLs — the test-rig escape
/// hatch [`check_release_url`] consults. Off by default, so `file:` is
/// not part of the capability's always-on surface: only a platform
/// deliberately run with `REMOTEASE_DEV_ALLOW_FILE_RELEASE_URL=1` (a
/// test rig staging a fixture tarball on the box) accepts it. The wasm
/// twin checks it inside the guest too, where the host controls the
/// environment — a plugin cannot enable the hatch for itself.
const FILE_RELEASE_URL_ENV: &str = "REMOTEASE_DEV_ALLOW_FILE_RELEASE_URL";

/// A tarball URL safe to embed single-quoted in the install script:
/// `https:` for a download over the network, or `file:` for a tarball
/// already staged on the box itself — the escape hatch test rigs use
/// (the box's own curl reads a local path; nothing crosses the wire and
/// the tarball's shape is still verified by the script), accepted only
/// under [`FILE_RELEASE_URL_ENV`]. `.tar.gz` only, printable-ASCII
/// with no `'` — a quote or whitespace would break out of the quoting.
/// Shared by [`opt_release_url`] (input parsing) and [`install_script`]
/// itself.
fn check_release_url(v: &str, field: &str) -> Result<(), CoreError> {
    let file_ok = std::env::var(FILE_RELEASE_URL_ENV).is_ok_and(|v| v == "1");
    if !v.starts_with("https://") && !(file_ok && v.starts_with("file://")) {
        return Err(CoreError::invalid(format!(
            "{field} must be an https:// URL (file:// requires {FILE_RELEASE_URL_ENV}=1)"
        )));
    }
    if !v.ends_with(".tar.gz") {
        return Err(CoreError::invalid(format!(
            "{field} must point to a .tar.gz tarball"
        )));
    }
    if !v.chars().all(|c| c.is_ascii_graphic() && c != '\'') {
        return Err(CoreError::invalid(format!(
            "{field} contains unsafe characters"
        )));
    }
    Ok(())
}

/// `input[field]` as an optional tarball URL override — validated by
/// [`check_release_url`].
fn opt_release_url(input: &Value, field: &str) -> Result<Option<String>, CoreError> {
    let v = match input.get(field) {
        None | Some(Value::Null) => return Ok(None),
        Some(v) => v
            .as_str()
            .ok_or_else(|| CoreError::invalid(format!("{field} must be a string")))?,
    };
    check_release_url(v, field)?;
    Ok(Some(v.to_string()))
}

/// `dev.setup`'s validated input.
#[derive(Debug)]
pub struct SetupInput {
    pub vps_id: i64,
    pub workspace: Option<String>,
    pub release_url: Option<String>,
    /// OS user to run as. `None` means the box's orchestration identity
    /// — byte-for-byte today's behavior.
    pub user: Option<String>,
}

pub fn setup_input(input: &Value) -> Result<SetupInput, CoreError> {
    Ok(SetupInput {
        vps_id: vps_id(input)?,
        workspace: opt_workspace(input, "workspace")?,
        release_url: opt_release_url(input, "release_url")?,
        user: input["user"].as_str().map(str::to_string),
    })
}

/// `dev.open`'s validated input — `dev.remote_ssh` shares the shape and
/// reuses this parser.
#[derive(Debug)]
pub struct OpenInput {
    pub vps_id: i64,
    pub workspace: Option<String>,
}

pub fn open_input(input: &Value) -> Result<OpenInput, CoreError> {
    Ok(OpenInput {
        vps_id: vps_id(input)?,
        workspace: opt_workspace(input, "workspace")?,
    })
}

/// `dev.uninstall`'s validated input.
#[derive(Debug)]
pub struct UninstallInput {
    pub vps_id: i64,
    /// OS user to run as. `None` means the box's orchestration identity
    /// — byte-for-byte today's behavior.
    pub user: Option<String>,
}

pub fn uninstall_input(input: &Value) -> Result<UninstallInput, CoreError> {
    Ok(UninstallInput {
        vps_id: vps_id(input)?,
        user: input["user"].as_str().map(str::to_string),
    })
}
