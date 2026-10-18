//! Clap definitions for the whole `remotease` surface: the long-running
//! modes (`serve`, `mcp`), the binary ops (`version`, `update`,
//! `completions`), and the full management CLI that mirrors the web UI —
//! hosts, providers, marketplace, dev, fleet, plugins, local VMs, jobs,
//! secrets, and the `dash` TUI.
//!
//! Style follows the premium-CLI conventions in
//! `docs/superpowers/specs/2026-10-06-remotease-cli-design.md`: every
//! command accepts the global output flags, destructive work confirms
//! unless `-y`, and data goes to stdout while chrome goes to stderr.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

/// Output format selection — `-o` on every command. `table` is the
/// default on a TTY; piped output degrades to the same shape with ASCII
/// borders and no color.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum OutputKind {
    /// Human-readable tables and styled output
    #[default]
    Table,
    /// Machine-readable JSON (secret-bearing fields redacted)
    Json,
    /// Machine-readable YAML (secret-bearing fields redacted)
    Yaml,
    /// Bare values / minimal decoration for scripts
    Plain,
}

/// Flags accepted on every subcommand. All are `global = true` so they
/// work before or after the command name (`remotease hosts list --json`
/// and `remotease --json hosts list` both parse).
#[derive(Args, Debug, Clone)]
pub struct GlobalArgs {
    /// Output format (table, json, yaml, plain)
    #[arg(short = 'o', long = "output", value_enum, global = true)]
    pub output: Option<OutputKind>,

    /// Shorthand for `-o json`
    #[arg(long, global = true)]
    pub json: bool,

    /// Disable ANSI colors (also honored: the NO_COLOR env var)
    #[arg(long, global = true)]
    pub no_color: bool,

    /// Open the platform directly instead of bridging to a running
    /// `remotease serve` — job-submitting work then runs in this
    /// process's runner, not the server's
    #[arg(long, global = true)]
    pub local: bool,

    /// Assume yes for every prompt — including destructive-approval
    /// checkpoints a job parks on
    #[arg(short = 'y', long, global = true)]
    pub yes: bool,

    /// Suppress progress chrome (spinners, notes); data still prints
    #[arg(short, long, global = true)]
    pub quiet: bool,

    /// More verbose diagnostics on stderr (repeatable)
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,
}

#[derive(Parser)]
#[command(
    name = "remotease",
    version = remotease_core::build_info::LONG,
    about = "Remotease — control plane for remote Linux infrastructure",
    long_about = "Remotease manages remote Linux machines, cloud providers, remote-dev \
                  workspaces, AI CLI fleets, and local VMs from one binary.\n\n\
                  Most commands bridge to a running `remotease serve` so CLI work \
                  lands in the same job runner the web UI watches; pass --local to \
                  operate on the data dir directly. Run bare `remotease` for an \
                  overview, or `remotease dash` for the interactive dashboard.",
    arg_required_else_help = false,
    after_help = "Examples:\n  remotease status                 # platform overview\n  remotease hosts import           # guided host onboarding\n  remotease market provision       # pick a plan, provision a box\n  remotease jobs watch 12          # follow a job's log live\n  remotease dash                   # full-screen dashboard\n\nDocs: https://github.com/ShubhanshuGautamSG/RemotEase"
)]
pub struct Cli {
    /// Path to the config file (default: <data-dir>/config.json)
    #[arg(long)]
    pub config: Option<PathBuf>,

    /// Override the data directory (config file defaults to <data-dir>/config.json)
    #[arg(long)]
    pub data_dir: Option<PathBuf>,

    /// Print the session token required by the local web UI
    #[arg(long, global = true)]
    pub print_token: bool,

    #[command(flatten)]
    pub global: GlobalArgs,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand)]
pub enum TokenAction {
    /// Print the session token the web UI asks for at sign-in
    Show,
    /// Generate a new session token and write it to config.json. Restart
    /// `serve` to apply; open sessions and browser logins end then.
    Rotate,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Open the data stores and serve the web UI + API
    Serve,
    /// Serve the capability spine as an MCP server over stdio — spawned
    /// agent CLIs attach here via the `remotease.mcp.json` fragment
    Mcp,
    /// Write a backup archive (database, sealed secrets, master key) to FILE
    Backup {
        /// Output `.tar.gz` (must not exist; written mode 0600)
        file: std::path::PathBuf,
        /// Leave the file-backend master key out (you must keep it yourself)
        #[arg(long)]
        no_key: bool,
    },
    /// Restore a backup archive into the data dir (stop `serve` first)
    Restore {
        file: std::path::PathBuf,
        /// Replace an existing install; old files are kept as *.pre-restore
        #[arg(long)]
        force: bool,
    },
    /// Manage the UI/API session token
    Token {
        #[command(subcommand)]
        action: TokenAction,
    },
    /// Print build identity: `remotease 0.1.0 (abc1234, built 2026-10-05)`
    Version,
    /// Internal: run PROGRAM inside the agent filesystem sandbox (Linux
    /// Landlock). Operator shells launch shell-capable agent CLIs this
    /// way; it never returns on success and never runs PROGRAM unsandboxed.
    #[command(hide = true)]
    SandboxExec {
        /// Path the program may read and execute (repeatable)
        #[arg(long = "ro")]
        read_only: Vec<std::path::PathBuf>,
        /// Path the program may read and write (repeatable)
        #[arg(long = "rw")]
        read_write: Vec<std::path::PathBuf>,
        /// The program and its arguments, after `--`
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Check the signed release manifest and, on unix, replace this
    /// binary with the verified artifact (keeps `<exe>.bak`). Windows
    /// prints manual instructions — a running exe cannot self-replace.
    Update {
        /// Fetch + verify + report only — never downloads or replaces
        #[arg(long)]
        dry_run: bool,
    },
    /// Emit shell completion scripts (bash, zsh, fish, powershell, elvish)
    #[command(long_about = "Emit a shell completion script to stdout.\n\n\
        bash:       remotease completions bash > ~/.local/share/bash-completion/completions/remotease\n\
        zsh:        remotease completions zsh > ~/.zfunc/_remotease  (then ensure ~/.zfunc is in fpath)\n\
        fish:       remotease completions fish > ~/.config/fish/completions/remotease.fish\n\
        powershell: remotease completions powershell >> $PROFILE")]
    Completions {
        /// Shell to generate completions for
        shell: clap_complete::Shell,
    },
    /// Platform overview — health, counts, and the serve endpoint
    #[command(after_help = "Bridges to the running serve when one answers on the \
        configured bind; with --local (or when none answers) it reads the data dir \
        directly. Try: remotease status --json")]
    Status,
    /// First-run onboarding: walks through importing a host or linking a
    /// cloud provider
    Init,
    /// Full-screen dashboard — inventory, jobs, providers, plugins, VMs
    /// (requires a running `remotease serve`)
    Dash,
    /// Managed hosts — the machines the Inventory page lists
    Hosts {
        #[command(subcommand)]
        command: HostsCommands,
    },
    /// Cloud provider credentials and catalogs
    Providers {
        #[command(subcommand)]
        command: ProvidersCommands,
    },
    /// Marketplace — search plans and provision boxes through linked
    /// providers
    Market {
        #[command(subcommand)]
        command: MarketCommands,
    },
    /// Remote development workspaces (remotease-dev on a host)
    Dev {
        #[command(subcommand)]
        command: DevCommands,
    },
    /// AI CLI fleet — install and watch agent CLIs on managed hosts
    Fleet {
        #[command(subcommand)]
        command: FleetCommands,
    },
    /// Manage wasm plugins installed under <data-dir>/plugins
    Plugins {
        #[command(subcommand)]
        command: PluginsCommands,
    },
    /// Local VMs — QEMU/libvirt boxes this host runs
    Vm {
        #[command(subcommand)]
        command: VmCommands,
    },
    /// Durable jobs — every long-running action lands here
    Jobs {
        #[command(subcommand)]
        command: JobsCommands,
    },
    /// Backlog — what the operator couldn't do yet; export it for the
    /// Remotease team
    #[command(
        after_help = "Examples:\n  remotease backlog list\n  remotease backlog export --to backlog.md\n  remotease backlog export --format json > backlog.json\n  remotease backlog done 3\n\nNothing is sent anywhere: export writes a file you share yourself."
    )]
    Backlog {
        #[command(subcommand)]
        command: BacklogCommands,
    },
    /// Sealed secret refs — material never leaves the platform
    Secrets {
        #[command(subcommand)]
        command: SecretsCommands,
    },
    /// Open an interactive shell — a local agent CLI, or a remote SSH
    /// shell on a managed host
    #[command(
        after_help = "Examples:\n  remotease shell                 # local system shell\n  remotease shell --cli claude    # Claude Code in the workspace\n  remotease shell --vps 3         # ssh -tt to host 3 under the platform's keys\n\nRequires a running `remotease serve` (the PTY bridge lives there)."
    )]
    Shell {
        #[command(subcommand)]
        command: Option<ShellCommands>,
        /// Host id or name — attach a remote shell on this box
        #[arg(long)]
        vps: Option<String>,
        /// Which CLI to run: claude, devin, aider, codex, gemini, or sh
        /// (default: sh)
        #[arg(
            long,
            default_value = "sh",
            value_parser = clap::builder::PossibleValuesParser::new(
                ["claude", "devin", "aider", "codex", "gemini", "sh"]
            )
        )]
        cli: String,
        /// Working directory — on the host for remote shells
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// SSH into a managed host — writes the platform ssh profile, then
    /// hands your terminal to the system ssh client
    Ssh {
        /// Host id or name
        vps: String,
        /// Extra args passed through to ssh
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run a command on a managed host over the platform's SSH layer and
    /// stream back the result
    Exec {
        /// Host id or name
        vps: String,
        /// Command to run remotely
        #[arg(required = true)]
        cmd: Vec<String>,
    },
    /// Invoke a platform capability directly — the escape hatch for
    /// anything not covered by a dedicated command
    #[command(
        after_help = "Examples:\n  remotease cap                          # list every capability\n  remotease cap vps.probe --describe     # show its input schema\n  remotease cap vps.list --input '{}'\n  remotease cap dev.status --input '{\"vps_id\": 1}'"
    )]
    Cap {
        /// Capability name, e.g. vps.list — omit to list all
        name: Option<String>,
        /// JSON input object, or @path to read it from a file
        #[arg(long)]
        input: Option<String>,
        /// Print the capability's input/output schema instead of invoking
        #[arg(long)]
        describe: bool,
    },
    /// Show the loaded configuration (token redacted) or its file path
    Config {
        #[command(subcommand)]
        command: ConfigCommands,
    },
}

#[derive(Subcommand)]
pub enum HostsCommands {
    /// List every managed host
    List,
    /// Show one host's full record — addresses, ssh profile refs,
    /// host-key fingerprint, status
    Show {
        /// Host id or name
        vps: String,
    },
    /// Import an existing machine over SSH — probes it, seals the
    /// password, and (optionally) walks straight into hardening
    #[command(
        after_help = "Examples:\n  remotease hosts import                          # interactive wizard\n  remotease hosts import --ip 203.0.113.10 --name web1   # prompts for the root password\n\nThe password is sealed into the secrets store; only its opaque ref is kept."
    )]
    Import {
        /// Machine's public IP
        #[arg(long)]
        ip: Option<String>,
        /// SSH port (default 22)
        #[arg(long)]
        ssh_port: Option<u16>,
        /// Friendly name shown in inventory (default: the IP)
        #[arg(long)]
        name: Option<String>,
        /// Root password — prefer omitting and answering the hidden prompt
        #[arg(long, hide_env_values = true, env = "REMOTEASE_IMPORT_PASSWORD")]
        password: Option<String>,
        /// Import with an SSH private key instead of a password (unencrypted
        /// key file, e.g. the one a cloud provider generated for you)
        #[arg(long, conflicts_with = "password")]
        key_file: Option<std::path::PathBuf>,
        /// Passphrase for an encrypted --key-file (omit to be prompted)
        #[arg(
            long,
            requires = "key_file",
            hide_env_values = true,
            env = "REMOTEASE_IMPORT_KEY_PASSPHRASE"
        )]
        key_passphrase: Option<String>,
        /// SSH user for key-based import (default: root)
        #[arg(long, requires = "key_file")]
        user: Option<String>,
    },
    /// Re-probe a host: reachability, OS, ssh handshake
    Probe {
        /// Host id or name
        vps: String,
    },
    /// Harden a host — non-root ssh user, key auth, password login off.
    /// Runs as a job with an approval checkpoint before changes apply.
    Harden {
        /// Host id or name
        vps: String,
        /// Print the planned steps without submitting the job
        #[arg(long)]
        dry_run: bool,
    },
    /// Write this host's ssh profile entry (~/.ssh/config.d/remotease-*)
    /// so `ssh <alias>` works in your own terminal
    Profile {
        /// Host id or name
        vps: String,
        /// Alias override (default: the host's name)
        #[arg(long)]
        alias: Option<String>,
    },
    /// Run a command on a host over the platform's SSH layer
    Exec {
        /// Host id or name
        vps: String,
        /// Command to run remotely
        #[arg(required = true)]
        cmd: Vec<String>,
    },
    /// Manually set a host's lifecycle status
    SetStatus {
        /// Host id or name
        vps: String,
        /// imported | reachable | hardening | hardened | unreachable | destroyed
        status: String,
    },
}

#[derive(Subcommand)]
pub enum ProvidersCommands {
    /// List linked cloud providers
    List,
    /// Link a provider — the API token goes to the secrets store, never
    /// to the shell's history or the process list
    #[command(
        after_help = "Examples:\n  remotease providers add digitalocean    # hidden token prompt\n  remotease providers add hetzner --token-file ~/.config/hcloud/token\n  remotease providers add oracle           # reuses ~/.oci/config, or --token-file <config+key>\n\nKnown provider ids come from `remotease providers list`."
    )]
    Add {
        /// Provider id (digitalocean, hetzner, vultr, linode, oracle, …)
        provider: String,
        /// Read the API token from a file instead of the prompt
        #[arg(long)]
        token_file: Option<PathBuf>,
    },
    /// Unlink a provider — drops the stored token ref and disconnects
    /// its server list
    Remove {
        /// Provider id
        provider: String,
    },
    /// Refresh the provider's server catalog against inventory
    Sync {
        /// Provider id — omit to sync all linked providers
        provider: Option<String>,
    },
    /// Instance plans a provider offers (sizes, regions, pricing)
    Plans {
        /// Provider id — omit to list every linked provider's plans
        provider: Option<String>,
    },
    /// Read-only check that a linked provider is ready to order from
    /// (credentials, zones, images, free-tier room…)
    Check {
        /// Provider id
        provider: String,
    },
    /// Poll a provider-side server's status
    Status {
        /// Provider id
        provider: String,
        /// Provider-side server id
        server_id: String,
    },
}

#[derive(Subcommand)]
pub enum MarketCommands {
    /// Search instance plans across linked providers
    #[command(
        after_help = "Examples:\n  remotease market search                       # every plan\n  remotease market search --provider vultr        # one provider\n  remotease market search --region fra1           # one region\n  remotease market search -o json | jq '.plans[0]'\n\nTip: pass --max-vcpus/--max-price to narrow the listing."
    )]
    Search {
        /// Restrict to one provider id
        #[arg(long)]
        provider: Option<String>,
        /// Restrict to one region slug
        #[arg(long)]
        region: Option<String>,
        /// Only plans with at most this many vCPUs
        #[arg(long)]
        max_vcpus: Option<u32>,
        /// Only plans at or below this monthly price (USD)
        #[arg(long)]
        max_price: Option<f64>,
    },
    /// Provision a server through a linked provider — runs as a job and
    /// lands in Inventory automatically
    #[command(
        after_help = "Example:\n  remotease market provision --provider digitalocean \\\n    --plan s-2vcpu-4gb --region fra1 --name web1\n\nOmit any flag to pick interactively."
    )]
    Provision {
        /// Provider id
        #[arg(long)]
        provider: Option<String>,
        /// Plan id from `market search`
        #[arg(long)]
        plan: Option<String>,
        /// Region slug
        #[arg(long)]
        region: Option<String>,
        /// Hostname for the new server
        #[arg(long)]
        name: Option<String>,
    },
    /// Destroy a provider-side server — destructive, asks once (or `-y`)
    Destroy {
        /// Provider id
        provider: String,
        /// Provider-side server id
        server_id: String,
    },
    /// Block until a provider-side server reaches a terminal status
    Wait {
        /// Provider id
        provider: String,
        /// Provider-side server id
        server_id: String,
        /// Give up after this many seconds (default 300)
        #[arg(long)]
        timeout_secs: Option<u64>,
    },
}

#[derive(Subcommand)]
pub enum DevCommands {
    /// Is remotease-dev installed on this host, and which workspaces
    /// exist?
    Status {
        /// Host id or name
        vps: String,
    },
    /// Install remotease-dev on a host — downloads the verified release,
    /// sets up the tunnel + ssh profile. Runs as a job.
    Setup {
        /// Host id or name
        vps: String,
        /// Workspace path on the host (default: ~/workspace)
        #[arg(long)]
        workspace: Option<String>,
        /// Pin a specific release URL instead of latest
        #[arg(long)]
        release_url: Option<String>,
    },
    /// Open a workspace tunnel and print the connection details
    Open {
        /// Host id or name
        vps: String,
        /// Workspace path on the host
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Tear down a workspace tunnel
    Close {
        /// Host id or name
        vps: String,
        /// Workspace path on the host
        #[arg(long)]
        workspace: Option<String>,
    },
    /// The ssh alias the workspace's ssh profile uses
    Ssh {
        /// Host id or name
        vps: String,
        /// Workspace path on the host
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Remove remotease-dev from a host — destructive, asks once
    Uninstall {
        /// Host id or name
        vps: String,
        /// Workspace path on the host
        #[arg(long)]
        workspace: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum FleetCommands {
    /// Show which agent CLIs are installed on a host and their versions
    List {
        /// Host id or name
        vps: String,
    },
    /// Verbose per-tool status (binary path, version, config presence)
    Status {
        /// Host id or name
        vps: String,
    },
    /// Install an agent CLI on a host — claude-code, codex, gemini-cli,
    /// or aider. Runs as a job.
    Install {
        /// Host id or name
        vps: String,
        /// Tool name (claude-code, codex, gemini-cli, aider)
        tool: String,
    },
    /// Upgrade an installed agent CLI
    Upgrade {
        /// Host id or name
        vps: String,
        /// Tool name
        tool: String,
    },
    /// Remove an agent CLI from a host
    Remove {
        /// Host id or name
        vps: String,
        /// Tool name
        tool: String,
    },
}

#[derive(Subcommand)]
pub enum PluginsCommands {
    /// List installed plugins — the same metadata `GET /api/plugins` serves
    List,
    /// Install a plugin: a local .wasm path is validated by loading it,
    /// then copied into <data-dir>/plugins; a plugin id from the signed
    /// catalog (`plugins search`) is staged via `plugin.install` on the
    /// running `remotease serve`
    Install {
        /// Path to a plugin .wasm file, or a plugin id from the catalog
        target: String,
    },
    /// Search the signed plugin catalog (`plugin.index` — the same rows
    /// the Plugins page browses)
    Search {
        /// Only show entries whose id, name, publisher, or description
        /// contains this (case-insensitive)
        query: Option<String>,
    },
    /// Report installed plugins against the catalog — `outdated` when a
    /// newer version exists, `drifted` when the local bytes differ from
    /// the catalog's for the same version
    Outdated,
    /// Stage the catalog's latest version over an installed plugin via
    /// `plugin.update` — refuses drifted installs and non-upgrades
    Update {
        /// Plugin id from the catalog (`plugins search`)
        plugin_id: String,
    },
    /// Review a plugin's requested capabilities and grant consent —
    /// activates it. Shows exactly which caps you're granting.
    Consent {
        /// Plugin id
        plugin_id: String,
    },
    /// Revoke a plugin's consent — deactivates it immediately without a
    /// restart
    Revoke {
        /// Plugin id
        plugin_id: String,
    },
    /// Generate a publisher signing keypair — writes the secret key
    /// file and prints the public key to trust
    Keygen {
        /// Path to write the secret key file (permissions 0600)
        #[arg(long)]
        out: PathBuf,
    },
    /// Sign a .wasm plugin, writing <name>.wasm.sig next to it
    Sign {
        /// Path to the plugin .wasm file
        path: PathBuf,
        /// Publisher name the signature claims
        #[arg(long)]
        publisher: String,
        /// Secret key file written by `plugins keygen`
        #[arg(long)]
        key: PathBuf,
    },
    /// Manage the trusted-publisher keystore — `.sig` files verify only
    /// against publishers added here
    Trust {
        #[command(subcommand)]
        command: TrustCommands,
    },
}

#[derive(Subcommand)]
pub enum TrustCommands {
    /// Trust a publisher's ed25519 public key (base64, as `plugins
    /// keygen` prints)
    Add {
        /// Publisher name `.sig` files will claim
        name: String,
        /// Base64 of the 32-byte verifying key
        pubkey: String,
    },
    /// Stop trusting a publisher — signatures claiming it fail closed
    /// immediately
    Remove { name: String },
    /// List trusted publishers
    List,
}

#[derive(Subcommand)]
pub enum VmCommands {
    /// List local VMs
    List,
    /// Detect what this host can run — qemu/libvirt availability,
    /// acceleration, default image settings
    Detect,
    /// Create a VM — downloads/uses a cloud image, allocates disk,
    /// runs as a job
    #[command(
        after_help = "Example:\n  remotease vm deploy --name dev1 --cpus 4 --memory-mb 8192 --disk-gb 40\n\nOmit flags to accept the detected defaults."
    )]
    Deploy {
        /// VM name (default: generated)
        #[arg(long)]
        name: Option<String>,
        /// vCPU count
        #[arg(long)]
        cpus: Option<u32>,
        /// RAM in MiB
        #[arg(long)]
        memory_mb: Option<u32>,
        /// Disk in GiB
        #[arg(long)]
        disk_gb: Option<u32>,
        /// Cloud image URL override
        #[arg(long)]
        image_url: Option<String>,
        /// sha256 for --image-url verification
        #[arg(long)]
        image_sha256: Option<String>,
        /// Image format hint
        #[arg(long)]
        image_kind: Option<String>,
    },
    /// Start a stopped VM
    Start {
        /// VM name
        name: String,
    },
    /// Stop a running VM — graceful unless --force
    Stop {
        /// VM name
        name: String,
        /// Hard power-off instead of ACPI shutdown
        #[arg(long)]
        force: bool,
    },
    /// Show a VM's runtime state and endpoints
    Status {
        /// VM name
        name: String,
    },
    /// Delete a VM and its disk — destructive, asks once (or `-y`)
    Destroy {
        /// VM name
        name: String,
    },
    /// Print the VM's VNC console endpoint — open it in a viewer
    /// (VNC is not rendered inside the terminal)
    Console {
        /// VM name
        name: String,
    },
}

#[derive(Subcommand)]
pub enum JobsCommands {
    /// List jobs, newest first
    List {
        /// Include finished jobs too (default: only live + recent)
        #[arg(long)]
        all: bool,
    },
    /// One job's full record — state, checkpoint, actor, timestamps
    Show {
        /// Job id
        id: i64,
    },
    /// Stream a job's log live — parked jobs prompt for approval
    /// inline (or print `jobs approve <id>` when piped)
    Watch {
        /// Job id
        id: i64,
    },
    /// Release a job parked at a destructive checkpoint
    Approve {
        /// Job id
        id: i64,
    },
    /// Print a job's persisted log backlog
    Log {
        /// Job id
        id: i64,
    },
}

#[derive(Subcommand)]
pub enum BacklogCommands {
    /// List suggestions, newest first
    List {
        /// open | exported | done | wontfix
        #[arg(long)]
        status: Option<String>,
    },
    /// Write the export document (open and already-sent suggestions);
    /// open ones are marked as sent
    Export {
        /// md | json
        #[arg(long, default_value = "md")]
        format: String,
        /// Write to this file instead of stdout
        #[arg(long)]
        to: Option<PathBuf>,
    },
    /// Mark a suggestion done
    Done { id: i64 },
    /// Dismiss a suggestion (won't do)
    Dismiss { id: i64 },
    /// Reopen a done or dismissed suggestion
    Reopen { id: i64 },
}

#[derive(Subcommand)]
pub enum SecretsCommands {
    /// Seal a password or key into the secrets store; prints only the
    /// opaque ref. The value is read from a hidden prompt, --stdin, or
    /// --file — never an argument.
    Put {
        /// password | key
        kind: String,
        /// Read the secret from stdin (first line)
        #[arg(long)]
        stdin: bool,
        /// Read the secret from a file
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Generate a fresh ed25519 keypair — the private half is sealed,
    /// the public half prints for authorized_keys use
    NewKey {
        /// Comment label for the public key (no newlines)
        label: String,
    },
    /// List secret refs and their kinds — never the material
    List,
}

#[derive(Subcommand)]
pub enum ShellCommands {
    /// List live shells this serve owns
    List,
    /// Kill a shell session
    Close {
        /// Shell id from `shell list`
        id: String,
    },
}

#[derive(Subcommand)]
pub enum ConfigCommands {
    /// Print the effective configuration (session token redacted)
    Show,
    /// Print the resolved config file path
    Path,
}

/// Every `remotease …` command the docs show must be a real command with
/// real flags. Placeholders (`<id>`, `[--force]`, `…`) are blanked, so this
/// checks that subcommands and flags exist, not that example values are
/// valid — a documented `remotease --print-token` that did nothing is the
/// kind of drift it catches.
#[cfg(test)]
mod docs_commands {
    use super::Cli;
    use clap::Parser;
    use clap::error::ErrorKind;
    use std::path::{Path, PathBuf};

    fn docs() -> Vec<PathBuf> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut files = vec![root.join("README.md"), root.join("e2e/README.md")];
        for e in std::fs::read_dir(root.join("docs")).unwrap().flatten() {
            if e.path().extension().is_some_and(|x| x == "md") {
                files.push(e.path());
            }
        }
        files.into_iter().filter(|p| p.exists()).collect()
    }

    /// Command lines from fenced code blocks and inline code spans.
    fn commands(text: &str) -> Vec<String> {
        let mut found = Vec::new();
        let mut fenced = false;
        for line in text.lines() {
            if line.trim_start().starts_with("```") {
                fenced = !fenced;
                continue;
            }
            if fenced {
                let l = line.trim().trim_start_matches("$ ");
                if l.starts_with("remotease ") || l == "remotease" {
                    found.push(l.to_owned());
                }
            } else {
                // `remotease …` inside backticks in prose and tables.
                let mut rest = line;
                while let Some(i) = rest.find('`') {
                    let after = &rest[i + 1..];
                    let Some(j) = after.find('`') else { break };
                    let span = after[..j].trim();
                    if span.starts_with("remotease ") {
                        found.push(span.to_owned());
                    }
                    rest = &after[j + 1..];
                }
            }
        }
        found
    }

    /// Turn a documented line into argv, or None when it is not a literal command.
    fn argv(line: &str) -> Option<Vec<String>> {
        // Trailing comment / explanation, pipes, redirects, and prose.
        let line = line.split(" #").next()?.split("   ").next()?.trim();
        if line.contains('|') || line.contains('>') || line.contains('…') || line.contains("...")
        {
            return None;
        }
        let rest = line.strip_prefix("remotease")?.trim_start();
        let mut out = vec!["remotease".to_owned()];
        let mut word = String::new();
        let mut optional = 0usize; // inside [ … ]: dropped entirely
        let mut placeholder = false; // inside < … >: becomes the word "x"
        let mut quote = None::<char>;
        for c in rest.chars() {
            match c {
                '"' | '\'' if quote.is_none() => quote = Some(c),
                c if Some(c) == quote => quote = None,
                _ if quote.is_some() => {
                    if optional == 0 {
                        word.push(c);
                    }
                }
                '[' => optional += 1,
                ']' if optional > 0 => optional -= 1,
                _ if optional > 0 => {}
                '<' => placeholder = true,
                '>' if placeholder => {
                    placeholder = false;
                    word.push('x');
                }
                _ if placeholder => {}
                ' ' => {
                    if !word.is_empty() {
                        out.push(std::mem::take(&mut word));
                    }
                }
                _ => word.push(c),
            }
        }
        if !word.is_empty() {
            out.push(word);
        }
        // "remotease serve" etc. only; skip a lone binary name.
        (out.len() > 1).then_some(out)
    }

    #[test]
    fn every_documented_command_exists() {
        let mut checked = 0;
        let mut bad = Vec::new();
        for file in docs() {
            let text = std::fs::read_to_string(&file).unwrap();
            for line in commands(&text) {
                let Some(args) = argv(&line) else { continue };
                // Only the first word after `remotease` decides it is a
                // command of ours (prose like `remotease mcp` bridge names
                // are commands too).
                checked += 1;
                match Cli::try_parse_from(&args) {
                    Ok(_) => {}
                    Err(e) => match e.kind() {
                        // Help/version exits, missing values and bad example
                        // values mean the command and flags exist.
                        ErrorKind::DisplayHelp
                        | ErrorKind::DisplayVersion
                        | ErrorKind::MissingRequiredArgument
                        | ErrorKind::MissingSubcommand
                        | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                        | ErrorKind::InvalidValue
                        | ErrorKind::ValueValidation
                        | ErrorKind::WrongNumberOfValues
                        | ErrorKind::TooFewValues
                        | ErrorKind::TooManyValues
                        | ErrorKind::ArgumentConflict => {}
                        _ => bad.push(format!(
                            "{}: `{}` → {}",
                            file.file_name().unwrap().to_string_lossy(),
                            line,
                            e.to_string().lines().next().unwrap_or("")
                        )),
                    },
                }
            }
        }
        assert!(
            checked > 60,
            "the doc scan found too few commands ({checked}) — has the format changed?"
        );
        assert!(
            bad.is_empty(),
            "documented commands that do not exist:\n{}",
            bad.join("\n")
        );
    }
}
