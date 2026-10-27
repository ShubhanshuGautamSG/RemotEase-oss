//! The `clis` app's pure core: the CLI catalog, generated remote script
//! text (probe / install / upgrade / remove), probe-output parsing,
//! input validation, and the capability schemas.
//!
//! Two shells share this module verbatim — the in-tree capabilities
//! (async [`remotease_registry::Capability`] impls that reroute every
//! platform touch through the registry's `ssh.*`/`inventory.*`
//! primitives) and the wasm32-wasip1 guest driving the same primitives
//! via `cap_call`. Nothing here touches the registry, inventory,
//! secrets, files, or the network, so it compiles cleanly on both
//! targets.
//!
//! The catalog is data, not code: each tool is a `{name, binary,
//! probe_cmd, version_cmd, install, upgrade, remove, requires}` row of
//! pure text, and the script generators splice those fragments under a
//! shared prelude — exactly the `dev` app's `install_script` pattern.
//! Scripts run on the box via `ssh.exec` (base64'd onto bash's stdin);
//! every download they name runs on the box too — nothing here, and no
//! test, fetches a real toolchain.

use serde_json::{Value, json};

/// The Node.js release `clis.install` bootstraps onto a box without one
/// — pinned to an LTS (v22.x "Jod"), bumped deliberately, never
/// "latest": the URL the box downloads is generated from this constant,
/// and a moving target would break `install_script`'s goldens.
pub const NODE_VERSION: &str = "22.23.2";

/// The `clis.remove` job's approval gate — the checkpoint after which
/// the remote teardown runs. `RemoveJob`'s `destructive_steps` and the
/// wasm twin's manifest `gated_steps` both name it.
pub const REMOVE_STEP: &str = "remove";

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

    use crate::core::CATALOG;

    pub fn list() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "description": "Probe the catalog's CLIs on the box and persist the observed state row (app_kv scope `clis`).",
                "properties": {
                    "vps_id": { "type": "integer" }
                },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "tools": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": { "type": "string" },
                                "installed": { "type": "boolean" },
                                "version": { "type": ["string", "null"] }
                            },
                            "required": ["name", "installed", "version"]
                        }
                    }
                },
                "required": ["tools"]
            }),
        )
    }

    fn tool_op(description: &str) -> (Value, Value) {
        (
            json!({
                "type": "object",
                "description": description,
                "properties": {
                    "vps_id": { "type": "integer" },
                    "tool": {
                        "type": "string",
                        "enum": CATALOG.iter().map(|t| t.name).collect::<Vec<_>>()
                    },
                    "user": {
                        "type": "string",
                        "pattern": "^[a-z_][a-z0-9_-]{0,31}$",
                        "description": "OS user to run as — defaults to the box's orchestration identity when omitted. Falls back to sudo -u <user> when that user has no own SSH credential configured."
                    }
                },
                "required": ["vps_id", "tool"],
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
        tool_op(
            "Install a catalog CLI on the box as a durable job (not approval-gated — it installs software the caller asked for and destroys nothing). npm tools get a managed node toolchain under ~/.remotease/node when the box lacks one.",
        )
    }

    pub fn upgrade() -> (Value, Value) {
        tool_op(
            "Upgrade a catalog CLI on the box as a durable job (not approval-gated). Equivalent to installing the latest release.",
        )
    }

    pub fn remove() -> (Value, Value) {
        tool_op(
            "Destructive: remove a catalog CLI from the box. Runs as an approval-gated durable job parked at the `remove` step before any remote removal.",
        )
    }
}

// ── catalog ─────────────────────────────────────────────────────────

/// What a tool's install/upgrade/remove needs resolved first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Requires {
    /// A node toolchain — [`ensure_node`] provisions the managed one
    /// under `~/.remotease/node` when no `node` answers on PATH.
    Node,
    /// uv or python3+pip — the box's own; there is no managed python.
    Python,
}

/// One agentic CLI the fleet manages — a pure-data row; the script
/// generators splice these fragments under a shared prelude.
#[derive(Debug)]
pub struct CliTool {
    /// Stable catalog id — the `tool` enum value in `clis.*` inputs and
    /// the `name` stored in `clis` scope rows.
    pub name: &'static str,
    /// The command name on PATH (npm package or binary name differs).
    pub binary: &'static str,
    /// Detection probe — exit 0 iff the tool is installed.
    pub probe_cmd: &'static str,
    /// Prints the installed version on stdout (first line is kept).
    pub version_cmd: &'static str,
    /// Shell fragment installing the tool — runs after [`ensure`] and
    /// the PATH prelude.
    pub install: &'static str,
    /// Shell fragment upgrading to the latest release.
    pub upgrade: &'static str,
    /// Shell fragment removing the tool — best-effort, guarded.
    pub remove: &'static str,
    pub requires: Requires,
}

/// Every CLI the fleet manages, in display order.
pub const CATALOG: &[CliTool] = &[CLAUDE_CODE, CODEX, GEMINI_CLI, AIDER];

/// `@anthropic-ai/claude-code` — binary `claude`.
const CLAUDE_CODE: CliTool = CliTool {
    name: "claude-code",
    binary: "claude",
    probe_cmd: "command -v claude",
    version_cmd: "claude --version",
    install: r#"npm install -g --prefix "$HOME/.remotease/npm" @anthropic-ai/claude-code"#,
    upgrade: r#"npm install -g --prefix "$HOME/.remotease/npm" @anthropic-ai/claude-code@latest"#,
    remove: "\
if command -v npm >/dev/null 2>&1; then
  npm uninstall -g --prefix \"$HOME/.remotease/npm\" @anthropic-ai/claude-code || true
fi
rm -f \"$HOME/.remotease/npm/bin/claude\"",
    requires: Requires::Node,
};

/// `@openai/codex` — binary `codex`.
const CODEX: CliTool = CliTool {
    name: "codex",
    binary: "codex",
    probe_cmd: "command -v codex",
    version_cmd: "codex --version",
    install: r#"npm install -g --prefix "$HOME/.remotease/npm" @openai/codex"#,
    upgrade: r#"npm install -g --prefix "$HOME/.remotease/npm" @openai/codex@latest"#,
    remove: "\
if command -v npm >/dev/null 2>&1; then
  npm uninstall -g --prefix \"$HOME/.remotease/npm\" @openai/codex || true
fi
rm -f \"$HOME/.remotease/npm/bin/codex\"",
    requires: Requires::Node,
};

/// `@google/gemini-cli` — binary `gemini`.
const GEMINI_CLI: CliTool = CliTool {
    name: "gemini-cli",
    binary: "gemini",
    probe_cmd: "command -v gemini",
    version_cmd: "gemini --version",
    install: r#"npm install -g --prefix "$HOME/.remotease/npm" @google/gemini-cli"#,
    upgrade: r#"npm install -g --prefix "$HOME/.remotease/npm" @google/gemini-cli@latest"#,
    remove: "\
if command -v npm >/dev/null 2>&1; then
  npm uninstall -g --prefix \"$HOME/.remotease/npm\" @google/gemini-cli || true
fi
rm -f \"$HOME/.remotease/npm/bin/gemini\"",
    requires: Requires::Node,
};

/// `aider-chat` — binary `aider`. Installs through uv when present,
/// else `pip --user`; there is no managed python — the box provides it.
const AIDER: CliTool = CliTool {
    name: "aider",
    binary: "aider",
    probe_cmd: "command -v aider",
    version_cmd: "aider --version",
    install: "\
if command -v uv >/dev/null 2>&1; then
  uv tool install aider-chat
elif command -v python3 >/dev/null 2>&1; then
  # PEP 668 boxes reject plain --user installs; retry opted-in.
  python3 -m pip install --user aider-chat || \\
    python3 -m pip install --user --break-system-packages aider-chat
else
  echo \"remotease-clis: aider needs uv or python3+pip on the box\" >&2
  exit 1
fi",
    upgrade: "\
if command -v uv >/dev/null 2>&1; then
  uv tool upgrade aider-chat || uv tool install --force aider-chat
elif command -v python3 >/dev/null 2>&1; then
  python3 -m pip install --user --upgrade aider-chat || \\
    python3 -m pip install --user --upgrade --break-system-packages aider-chat
else
  echo \"remotease-clis: aider needs uv or python3+pip on the box\" >&2
  exit 1
fi",
    remove: "\
if command -v uv >/dev/null 2>&1; then
  uv tool uninstall aider-chat 2>/dev/null || true
fi
if command -v python3 >/dev/null 2>&1; then
  # Uninstall only a user-site copy (what `pip install --user` laid
  # down) — a system-wide aider-chat under /usr is the box's own, not
  # Remotease's, and must survive the teardown.
  AIDER_LOC=\"$(python3 -m pip show aider-chat 2>/dev/null | awk -F': ' '/^Location:/ {print $2}')\"
  case \"$AIDER_LOC\" in
    \"$HOME\"*) python3 -m pip uninstall -y aider-chat 2>/dev/null || true ;;
  esac
fi
rm -f \"$HOME/.local/bin/aider\"",
    requires: Requires::Python,
};

/// `catalog[name]` — the `tool` input must be a known catalog entry.
pub fn tool(name: &str) -> Result<&'static CliTool, CoreError> {
    CATALOG
        .iter()
        .find(|t| t.name == name)
        .ok_or_else(|| CoreError::invalid(format!("unknown tool {name:?}")))
}

// ── generated remote text ───────────────────────────────────────────

/// Every generated script's PATH prelude: managed node, managed npm
/// prefix, and the `pip --user` bin dir ahead of the system PATH — a
/// managed install is found before a stray system copy, and tools the
/// box already has still resolve.
const PATH_PRELUDE: &str =
    r#"export PATH="$HOME/.remotease/node/bin:$HOME/.remotease/npm/bin:$HOME/.local/bin:$PATH""#;

/// Writes [`PATH_PRELUDE`] into `~/.bashrc` and bash's login-shell
/// startup file so a tool installed under the managed dirs resolves as
/// a bare command in the *next* session too — not just the one running
/// this script. `.bashrc` covers interactive non-login shells; for the
/// login file, bash reads the *first* of `.bash_profile`, `.bash_login`,
/// `.profile` that exists, so this picks whichever one actually applies
/// rather than always writing `.profile` (a no-op on an account with its
/// own `.bash_profile`). `grep -qF` guards each append so re-running
/// install (or installing a second tool) never duplicates the line.
///
/// Out of scope: a bare, non-interactive `ssh host cmd` (no `-t`, no
/// login shell) reads neither file — only `$BASH_ENV`, which requires
/// `PermitUserEnvironment` on the box's sshd. Remotease's own remote
/// exec (`dev.remote_ssh`/`ssh.exec`) already exports PATH explicitly
/// per-command and is unaffected either way.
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

/// The managed node toolchain bootstrap — installed to
/// `~/.remotease/node` when either `node` or `npm` is missing from PATH
/// (a `node`-only box is common; the managed dist ships both, and the
/// managed dirs lead `PATH_PRELUDE` so they win over a partial system
/// install). The download runs on the box over the pinned `nodejs.org`
/// dist URL; `uname -m` selects the arch.
fn ensure_node() -> String {
    format!(
        r#"# Managed node toolchain — installed to ~/.remotease/node when node or npm is absent.
if ! command -v node >/dev/null 2>&1 || ! command -v npm >/dev/null 2>&1; then
  case "$(uname -m)" in
    x86_64) NODE_ARCH='x64' ;;
    aarch64|arm64) NODE_ARCH='arm64' ;;
    *) echo "remotease-clis: unsupported arch $(uname -m) — node ships linux-x64/arm64" >&2; exit 1 ;;
  esac
  NODE_URL="https://nodejs.org/dist/v{NODE_VERSION}/node-v{NODE_VERSION}-linux-$NODE_ARCH.tar.xz"
  TARBALL="$HOME/.remotease/node.tar.xz"
  mkdir -p "$HOME/.remotease"
  rm -f "$TARBALL"
  DOWNLOADED=0
  # curl primary; a failed curl (not just an absent one) retries
  # through wget before giving up — same ladder as dev.setup.
  if command -v curl >/dev/null 2>&1 && curl -fsSL "$NODE_URL" -o "$TARBALL"; then
    DOWNLOADED=1
  elif command -v wget >/dev/null 2>&1 && wget -qO "$TARBALL" "$NODE_URL"; then
    DOWNLOADED=1
  fi
  if [ "$DOWNLOADED" -eq 0 ]; then
    echo "remotease-clis: node download failed (need curl or wget)" >&2
    exit 1
  fi
  # Discover the tarball's top dir (node-v<ver>-linux-<arch>) rather
  # than trusting ours — read tar's whole stream: `head -n1` exits
  # early, tar takes SIGPIPE, and pipefail reports 141.
  TOP="$(tar -tJf "$TARBALL" | awk -F/ 'NR == 1 {{print $1}}')"
  if [ -z "$TOP" ]; then
    echo "remotease-clis: node tarball has no top-level directory" >&2
    exit 1
  fi
  # The discovered name feeds `rm -rf`/`mv` below — reject `.`/`..`,
  # slashes, leading dashes, and whitespace so a hostile tarball can't
  # wander out of ~/.remotease or be parsed as rm options.
  case "$TOP" in
    .|..|*/*|-*|*[[:space:]]*)
      echo "remotease-clis: unsafe tarball top-level name '$TOP'" >&2
      exit 1
      ;;
  esac
  rm -rf -- "$HOME/.remotease/$TOP" "$HOME/.remotease/node"
  tar -xJf "$TARBALL" -C "$HOME/.remotease"
  rm -f "$TARBALL"
  if [ ! -x "$HOME/.remotease/$TOP/bin/node" ]; then
    echo "remotease-clis: no bin/node under '$TOP' — not a node tarball?" >&2
    exit 1
  fi
  mv "$HOME/.remotease/$TOP" "$HOME/.remotease/node"
  hash -r 2>/dev/null || true
fi
if ! command -v node >/dev/null 2>&1 || ! command -v npm >/dev/null 2>&1; then
  echo "remotease-clis: node+npm required — managed bootstrap did not provide them" >&2
  exit 1
fi
mkdir -p "$HOME/.remotease/npm""#
    )
}

/// The `requires` gate spliced ahead of a tool's install/upgrade
/// fragment: npm tools get the managed-node bootstrap; python tools get
/// a presence check (the platform does not manage python).
fn ensure(requires: Requires) -> String {
    match requires {
        Requires::Node => ensure_node(),
        Requires::Python => "\
# aider needs uv or python3+pip — whichever the box already has.
if ! command -v uv >/dev/null 2>&1 && ! command -v python3 >/dev/null 2>&1; then
  echo \"remotease-clis: no uv and no python3 — nothing to install aider with\" >&2
  exit 1
fi"
        .to_string(),
    }
}

/// One tool's line in the probe script's output protocol:
/// `name\t<version>` when installed, `name\t` (empty field) when absent,
/// `name\t-` when installed but the version command produced nothing —
/// a `-` keeps "installed, unversioned" distinct from "absent".
fn probe_line(tool: &CliTool) -> String {
    format!(
        "printf '{name}\\t'\n\
         if {probe} >/dev/null 2>&1; then\n\
         \x20 _v=\"$({ver} 2>/dev/null | head -n 1)\"; printf '%s\\n' \"${{_v:--}}\"\n\
         else\n\
         \x20 printf '\\n'\n\
         fi\n",
        name = tool.name,
        probe = tool.probe_cmd,
        ver = tool.version_cmd,
    )
}

/// The whole-catalog probe `clis.list` runs on the box — one script, one
/// `ssh.exec`, output parseable line-by-line by [`probe_statuses`].
/// Always exits 0: a tool whose probe fails is "absent", not an error.
pub fn probe_script() -> String {
    let mut s = format!(
        "set -u\n# remotease clis.list — generated; one `name\\tversion` line per catalog tool.\n{PATH_PRELUDE}\n"
    );
    for t in CATALOG {
        s.push_str(&probe_line(t));
    }
    s
}

/// The single-tool probe a fleet job runs after install/upgrade/remove —
/// same output protocol as [`probe_script`], one line.
pub fn probe_one(tool: &CliTool) -> String {
    format!(
        "set -u\n# remotease clis — single-tool re-probe.\n{PATH_PRELUDE}\n{}",
        probe_line(tool)
    )
}

/// The install script `clis.install` runs on the box: dependency
/// bootstrap → the catalog's install fragment → a hard verify — a
/// script that exits 0 without the binary on PATH lies, so the tail
/// re-checks `probe_cmd` itself.
pub fn install_script(tool: &CliTool) -> String {
    format!(
        "set -euo pipefail\n\
         # remotease clis.install {name} — generated; safe to re-run.\n\
         {PATH_PRELUDE}\n\
         {ensure}\n\
         {install}\n\
         if ! {probe} >/dev/null 2>&1; then\n\
         \x20 echo 'remotease-clis: {binary} is not on PATH after install' >&2\n\
         \x20 exit 1\n\
         fi\n\
         {persist}\n\
         echo \"remotease-clis: {name} installed\"\n",
        name = tool.name,
        binary = tool.binary,
        ensure = ensure(tool.requires),
        install = tool.install,
        probe = tool.probe_cmd,
        persist = persist_path_prelude(),
    )
}

/// The upgrade script `clis.upgrade` runs — same shape as install; the
/// catalog's upgrade fragment is the only difference.
pub fn upgrade_script(tool: &CliTool) -> String {
    format!(
        "set -euo pipefail\n\
         # remotease clis.upgrade {name} — generated; safe to re-run.\n\
         {PATH_PRELUDE}\n\
         {ensure}\n\
         {upgrade}\n\
         if ! {probe} >/dev/null 2>&1; then\n\
         \x20 echo 'remotease-clis: {binary} is not on PATH after upgrade' >&2\n\
         \x20 exit 1\n\
         fi\n\
         echo \"remotease-clis: {name} upgraded\"\n",
        name = tool.name,
        binary = tool.binary,
        ensure = ensure(tool.requires),
        upgrade = tool.upgrade,
        probe = tool.probe_cmd,
    )
}

/// The teardown script `clis.remove` runs past its approval gate.
/// Best-effort end to end: no `set -e`, the catalog's remove fragment
/// is already guarded, and the script always exits 0 after reporting.
pub fn remove_script(tool: &CliTool) -> String {
    format!(
        "set -uo pipefail\n\
         # remotease clis.remove {name} — generated; runs only after job approval.\n\
         {PATH_PRELUDE}\n\
         {remove}\n\
         echo \"remotease-clis: remove complete — {name}\"\n\
         exit 0\n",
        name = tool.name,
        remove = tool.remove,
    )
}

// ── probe parsing ───────────────────────────────────────────────────

/// One catalog tool's observed state after a probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolStatus {
    /// Catalog name (`&'static` — always a CATALOG entry's name).
    pub name: &'static str,
    pub installed: bool,
    /// `Some` carries the version line; `None` means absent or
    /// installed-but-unversioned (the probe's `-` marker).
    pub version: Option<String>,
}

/// Parse `name\t<version|->` lines from a probe script's stdout into a
/// per-catalog status. Lines are matched on the first tab only — a
/// version string may itself contain spaces or punctuation. A tool
/// whose line never appears (truncated output) reports absent.
pub fn probe_statuses(stdout: &str) -> Vec<ToolStatus> {
    CATALOG
        .iter()
        .map(|t| {
            let prefix = format!("{}\t", t.name);
            let field = stdout.lines().find_map(|line| line.strip_prefix(&prefix));
            match field {
                // No line, or an empty field: the probe found nothing.
                None | Some("") => ToolStatus {
                    name: t.name,
                    installed: false,
                    version: None,
                },
                // `-` is the script's installed-but-unversioned marker.
                Some("-") => ToolStatus {
                    name: t.name,
                    installed: true,
                    version: None,
                },
                Some(v) => ToolStatus {
                    name: t.name,
                    installed: true,
                    version: Some(v.trim().to_string()),
                },
            }
        })
        .collect()
}

/// The single-tool probe result: `None` = absent (empty field),
/// `Some(v)` = installed (`None` inside when unversioned).
pub fn probe_one_result(stdout: &str) -> Option<Option<String>> {
    let line = stdout.lines().next()?;
    let field = line.split_once('\t').map(|(_, v)| v)?;
    match field.trim() {
        "" => None,
        "-" => Some(None),
        v => Some(Some(v.to_string())),
    }
}

// ── state records ───────────────────────────────────────────────────

/// Unix-seconds text for `probed_at`, matching the inventory's other
/// TEXT timestamps.
fn now_secs() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string()
}

/// The `inventory.clis.set` payload `clis.list` persists: installed
/// tools only, in catalog order.
pub fn record(vps_id: i64, statuses: &[ToolStatus]) -> Value {
    json!({
        "vps_id": vps_id,
        "tools": statuses
            .iter()
            .filter(|s| s.installed)
            .map(|s| json!({ "name": s.name, "version": s.version }))
            .collect::<Vec<_>>(),
        "probed_at": now_secs(),
    })
}

/// Rebuild the stored record after a job's single-tool re-probe:
/// `installed` upserts `{name, version}`; `!installed` drops the tool.
/// A missing or malformed stored row starts from an empty tool list —
/// the write is the app's observed state, not a merge of untrusted
/// text. `probed_at` refreshes on every write.
pub fn record_after_probe(
    stored: Option<&Value>,
    vps_id: i64,
    name: &str,
    installed: bool,
    version: Option<&str>,
) -> Value {
    let mut tools: Vec<Value> = stored
        .and_then(|r| r["tools"].as_array())
        .into_iter()
        .flatten()
        .filter(|t| t["name"].as_str().is_some())
        .filter(|t| t["name"].as_str() != Some(name))
        .cloned()
        .collect();
    if installed {
        tools.push(json!({ "name": name, "version": version }));
    }
    tools.sort_by_key(|t| t["name"].as_str().unwrap_or_default().to_string());
    json!({
        "vps_id": vps_id,
        "tools": tools,
        "probed_at": now_secs(),
    })
}

// ── input parsing ───────────────────────────────────────────────────

/// `input["vps_id"]` as a required integer — shared by every `clis.*`
/// parser.
pub fn vps_id(input: &Value) -> Result<i64, CoreError> {
    input["vps_id"]
        .as_i64()
        .ok_or_else(|| CoreError::invalid("vps_id must be an integer"))
}

/// `clis.install`/`clis.upgrade`/`clis.remove`'s validated input.
#[derive(Debug)]
pub struct OpInput {
    pub vps_id: i64,
    pub tool: &'static CliTool,
    /// OS user to run as. `None` means the box's orchestration identity
    /// — byte-for-byte today's behavior.
    pub user: Option<String>,
}

pub fn op_input(input: &Value) -> Result<OpInput, CoreError> {
    let name = input["tool"]
        .as_str()
        .ok_or_else(|| CoreError::invalid("tool must be a string"))?;
    Ok(OpInput {
        vps_id: vps_id(input)?,
        tool: tool(name)?,
        user: input["user"].as_str().map(str::to_string),
    })
}
