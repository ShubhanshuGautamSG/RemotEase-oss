//! Operator mode: launch the user's own agent CLI as a Remotease operator.
//!
//! The agent gets (a) a generated brief — operating rules, a catalog of
//! the capabilities it may call, and the live platform context — and
//! (b) the platform's MCP server, delivered the way each CLI supports.
//! Where a CLI can be locked to the Remotease MCP tools it is; where it
//! cannot, the launch says so (`restricted: false`) so the UI can tell the
//! user Remotease cannot guarantee the agent stayed inside the platform.
//! The hard guarantee never moves: every capability call still goes
//! through the registry (authz, schema, approval gates, audit).
//!
//! This module is pure planning — no I/O — so the per-CLI delivery table
//! is golden-tested; `ShellManager::open_operator` performs the writes.

use std::path::{Path, PathBuf};

use remotease_registry::CapabilityMeta;
use serde::Serialize;

use crate::CliKind;

/// What the launch achieved, surfaced to the UI as a badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct OperatorInfo {
    /// The CLI is attached to the Remotease MCP server.
    pub mcp: bool,
    /// The CLI's own tools (shell, file edit, …) were switched off, so the
    /// Remotease MCP tools are all it has.
    pub restricted: bool,
}

/// Files to write into the per-session workspace, the argv to spawn the
/// CLI with, and what that achieves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OperatorPlan {
    /// `(path relative to the workspace, contents)`.
    pub files: Vec<(PathBuf, String)>,
    pub args: Vec<String>,
    pub info: OperatorInfo,
}

const MAX_CATALOG_LINE: usize = 160;

/// The operator brief: rules + capability catalog + platform context.
pub(crate) fn render_brief(catalog: &[CapabilityMeta], context_doc: &str) -> String {
    let mut caps: Vec<&CapabilityMeta> = catalog.iter().collect();
    caps.sort_by(|a, b| a.name.cmp(&b.name));

    let mut doc = String::from(
        "# You are the Remotease operator\n\n\
         The user will describe what they want in plain English. Achieve it\n\
         using **only** the Remotease capabilities listed below, called as MCP\n\
         tools from the `remotease` server. Do not use any other way to touch\n\
         their machines.\n\n\
         ## Rules\n\n\
         1. First work out which capabilities can do the job; say briefly what\n\
         you will do, then do it.\n\
         2. Destructive capabilities park for human approval inside\n\
         Remotease — tell the user to approve them in the Jobs page; never try\n\
         to bypass this.\n\
         3. Never ask for, print, or store secrets. `kind:ulid` strings are\n\
         opaque references; the material behind them is not available to you.\n\
         Passwords, keys and tokens go in through Remotease's own forms (Import\n\
         for hosts, Marketplace for provider tokens), so send the user there\n\
         and never collect them in this chat.\n\
         4. If the request needs something no capability can do, **stop**:\n\
         tell the user plainly, check `backlog.list` and record it with\n\
         `backlog.suggest` (both if listed below), then tell the user it is\n\
         on the Backlog page. Do not improvise a workaround outside Remotease.\n\
         5. When you finish a task, record one or two plain sentences of what\n\
         you did, with the job ids you started, via `audit.note` (if listed\n\
         below). It shows on the Activity page.\n\n\
         ## Capabilities you can call\n\n",
    );

    if caps.is_empty() {
        doc.push_str("- (none registered)\n");
    }
    let mut current_app = "";
    for cap in &caps {
        let app = cap.name.split('.').next().unwrap_or("");
        if app != current_app {
            doc.push_str(&format!("\n### {app}\n"));
            current_app = app;
        }
        let mut line = format!("- `{}`", cap.name);
        let mut tags = Vec::new();
        if cap.flags.destructive {
            tags.push("destructive — needs approval");
        }
        if cap.flags.long_running {
            tags.push("long-running job");
        }
        if !tags.is_empty() {
            line.push_str(&format!(" [{}]", tags.join(", ")));
        }
        if let Some(d) = cap.schema.input.get("description").and_then(|v| v.as_str()) {
            let d: String = d.split_whitespace().collect::<Vec<_>>().join(" ");
            let d: String = d.chars().take(MAX_CATALOG_LINE).collect();
            line.push_str(&format!(" — {d}"));
        }
        line.push('\n');
        doc.push_str(&line);
    }

    doc.push_str("\n---\n\n");
    doc.push_str(context_doc);
    doc
}

/// Project-level Devin config written into the operator workspace: the
/// Remotease MCP tools run without a confirmation prompt.
const DEVIN_PROJECT_CONFIG: &str = r#"{"permissions":{"allow":["mcp__remotease__*"]}}"#;

/// Per-CLI delivery table. `brief` is the rendered brief, `mcp_config` the
/// absolute path of the `remotease.mcp.json` fragment, `mcp_json` its text,
/// `brief_path` where the brief file will live in the workspace.
///
/// Verified against the installed CLIs (2026-10-10):
/// - `claude`: `--append-system-prompt`, `--mcp-config`, `--strict-mcp-config`,
///   `--tools ""` (no built-in tools), `--allowedTools`,
///   `--setting-sources local` (no user CLAUDE.md/hooks; login still works).
/// - `devin`: project-scoped `.devin/mcp_config.json` (same `mcpServers`
///   shape), an always-on rule in `.windsurf/rules/*.md` (needs the
///   `trigger: always_on` frontmatter), and `.devin/config.json`
///   permissions pre-approving `mcp__remotease__*`. Devin still loads the
///   user's own rule sources (`~/.claude/CLAUDE.md`, Windsurf global
///   rules, plugin `AGENTS.md`); there is no switch to turn those off.
///
/// Others are best effort and flagged `mcp: false` / `restricted: false`.
pub(crate) fn plan(
    cli: CliKind,
    brief: &str,
    mcp_config: &Path,
    mcp_json: &str,
    brief_path: &Path,
) -> Option<OperatorPlan> {
    let brief_file = (PathBuf::from("remotease-brief.md"), brief.to_string());
    let cfg = mcp_config.to_string_lossy().into_owned();
    Some(match cli {
        CliKind::Claude => OperatorPlan {
            files: vec![brief_file],
            args: vec![
                "--mcp-config".into(),
                cfg,
                // Only the servers named above — no user-level MCP servers
                // sneaking extra tools in.
                "--strict-mcp-config".into(),
                // `""` switches every built-in tool off (shell, edit, web…),
                // leaving the Remotease MCP tools as the whole toolbox.
                "--tools".into(),
                String::new(),
                // Remotease's own approval gates guard destructive work, so
                // calls to its tools need no extra per-call prompt.
                "--allowedTools".into(),
                "mcp__remotease".into(),
                // Skip user/project settings: the user's own CLAUDE.md,
                // hooks and permission rules are for their coding
                // sessions, not for the operator (seen leaking in a real
                // run). Login is unaffected.
                "--setting-sources".into(),
                "local".into(),
                "--append-system-prompt".into(),
                brief.to_string(),
            ],
            info: OperatorInfo {
                mcp: true,
                restricted: true,
            },
        },
        CliKind::Devin => OperatorPlan {
            files: vec![
                brief_file,
                (
                    PathBuf::from(".devin/mcp_config.json"),
                    mcp_json.to_string(),
                ),
                // Without `trigger: always_on` Devin files the rule as
                // "manual" and never applies it (seen in a real run).
                (
                    PathBuf::from(".windsurf/rules/remotease.md"),
                    format!("---\ntrigger: always_on\n---\n\n{brief}"),
                ),
                // Pre-approve the Remotease tools only, as `--allowedTools`
                // does for Claude Code; Devin's own tools keep asking.
                (
                    PathBuf::from(".devin/config.json"),
                    DEVIN_PROJECT_CONFIG.to_string(),
                ),
            ],
            args: Vec::new(),
            // Devin keeps its own exec/edit tools; only guidance + MCP.
            info: OperatorInfo {
                mcp: true,
                restricted: false,
            },
        },
        CliKind::Aider => OperatorPlan {
            files: vec![brief_file],
            args: vec![
                "--mcp-servers".into(),
                cfg,
                "--read".into(),
                brief_path.to_string_lossy().into_owned(),
            ],
            info: OperatorInfo {
                mcp: true,
                restricted: false,
            },
        },
        CliKind::Codex => OperatorPlan {
            files: vec![brief_file, (PathBuf::from("AGENTS.md"), brief.to_string())],
            args: Vec::new(),
            // MCP lives in user-level config for codex; not automated.
            info: OperatorInfo {
                mcp: false,
                restricted: false,
            },
        },
        CliKind::Gemini => OperatorPlan {
            files: vec![brief_file, (PathBuf::from("GEMINI.md"), brief.to_string())],
            args: Vec::new(),
            info: OperatorInfo {
                mcp: false,
                restricted: false,
            },
        },
        // A plain shell is not an agent.
        CliKind::Sh => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use remotease_registry::{CapabilityFlags, CapabilitySchema};
    use serde_json::json;

    fn cap(name: &str, destructive: bool, long: bool, desc: Option<&str>) -> CapabilityMeta {
        let mut input = json!({"type": "object"});
        if let Some(d) = desc {
            input["description"] = json!(d);
        }
        CapabilityMeta {
            name: name.to_string(),
            flags: CapabilityFlags {
                destructive,
                human_only: false,
                long_running: long,
            },
            schema: CapabilitySchema {
                input,
                output: json!({}),
            },
        }
    }

    #[test]
    fn brief_lists_capabilities_grouped_by_app_with_flags() {
        let brief = render_brief(
            &[
                cap("vps.harden", true, true, Some("Harden   a box\nvia ssh")),
                cap("clis.list", false, false, None),
                cap("vps.list", false, false, Some("List boxes")),
            ],
            "## VPS inventory\n- (none)\n",
        );
        let clis = brief.find("### clis").unwrap();
        let vps = brief.find("### vps").unwrap();
        assert!(clis < vps, "apps are sorted");
        assert!(brief.contains("- `clis.list`\n"));
        assert!(brief.contains("- `vps.list` — List boxes"));
        assert!(brief.contains(
            "- `vps.harden` [destructive — needs approval, long-running job] — Harden a box via ssh"
        ));
        assert!(brief.contains("only** the Remotease capabilities"));
        assert!(brief.ends_with("## VPS inventory\n- (none)\n"));
    }

    #[test]
    fn long_descriptions_are_clipped() {
        let long = "x".repeat(500);
        let brief = render_brief(&[cap("a.b", false, false, Some(&long))], "");
        let line = brief.lines().find(|l| l.starts_with("- `a.b`")).unwrap();
        assert!(line.len() < 220, "{}", line.len());
    }

    fn plan_for(cli: CliKind) -> Option<OperatorPlan> {
        plan(
            cli,
            "BRIEF",
            Path::new("/d/remotease.mcp.json"),
            "{\"mcpServers\":{}}",
            Path::new("/w/remotease-brief.md"),
        )
    }

    #[test]
    fn claude_is_locked_to_the_remotease_mcp_tools() {
        let p = plan_for(CliKind::Claude).unwrap();
        assert_eq!(
            p.args,
            vec![
                "--mcp-config",
                "/d/remotease.mcp.json",
                "--strict-mcp-config",
                "--tools",
                "",
                "--allowedTools",
                "mcp__remotease",
                "--setting-sources",
                "local",
                "--append-system-prompt",
                "BRIEF",
            ]
        );
        assert_eq!(
            p.info,
            OperatorInfo {
                mcp: true,
                restricted: true
            }
        );
    }

    #[test]
    fn devin_gets_project_mcp_config_and_always_on_rule() {
        let p = plan_for(CliKind::Devin).unwrap();
        assert!(p.args.is_empty());
        let paths: Vec<&Path> = p.files.iter().map(|(p, _)| p.as_path()).collect();
        assert!(paths.contains(&Path::new(".devin/mcp_config.json")));
        assert!(paths.contains(&Path::new(".windsurf/rules/remotease.md")));
        assert!(paths.contains(&Path::new(".devin/config.json")));
        let file = |name: &str| {
            p.files
                .iter()
                .find(|(path, _)| path == Path::new(name))
                .map(|(_, body)| body.as_str())
                .unwrap()
        };
        assert!(
            file(".windsurf/rules/remotease.md").starts_with("---\ntrigger: always_on\n---\n"),
            "without the frontmatter Devin treats the rule as manual"
        );
        let config: serde_json::Value = serde_json::from_str(file(".devin/config.json")).unwrap();
        assert_eq!(
            config["permissions"]["allow"],
            serde_json::json!(["mcp__remotease__*"])
        );
        assert_eq!(
            p.info,
            OperatorInfo {
                mcp: true,
                restricted: false
            }
        );
    }

    #[test]
    fn others_are_flagged_unrestricted_and_sh_is_not_an_agent() {
        for cli in [CliKind::Aider, CliKind::Codex, CliKind::Gemini] {
            assert!(!plan_for(cli).unwrap().info.restricted, "{cli:?}");
        }
        assert!(
            plan_for(CliKind::Codex)
                .unwrap()
                .files
                .iter()
                .any(|(p, _)| p == Path::new("AGENTS.md"))
        );
        assert!(
            plan_for(CliKind::Gemini)
                .unwrap()
                .files
                .iter()
                .any(|(p, _)| p == Path::new("GEMINI.md"))
        );
        assert!(!plan_for(CliKind::Codex).unwrap().info.mcp);
        assert!(plan_for(CliKind::Sh).is_none());
    }
}
