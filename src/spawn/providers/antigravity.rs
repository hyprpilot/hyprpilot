//! Antigravity (`agy`) native-flag projection — interactive launches only.
//!
//! agy takes model, effort and mode as flags, but has no flag for an MCP
//! config file or a system prompt. It does read `AGENTS.md` and
//! `.agents/mcp_config.json` from every workspace folder, and
//! `--add-dir` adds one, so both ride a 0700 per-launch directory passed
//! as `--add-dir`. MCP approval rides `--settings`, a session-only
//! `settings.json` overlay, as `permissions.allow` rules.
//!
//! Headless and harness launches are refused. Google's terms for
//! consumer sign-in forbid an agent or harness driving `agy -p`
//! (antigravity-cli#1493); scripting it with an API key is the
//! supported route, and that is a plain `agy` invocation, not a
//! hyprpilot profile.

use std::collections::BTreeSet;

use anyhow::{bail, Result};
use serde_json::{json, Map, Value};

use crate::mcp::{MCPDefinition, McpTransport};
use crate::resolve::profile::ResolvedProfile;

use super::argv::{combined_args, has_flag};
use super::{
    base_command, is_exact_tool_name, mcp_leaf_pattern, mcp_transports, HarnessProjection, Resume, SpawnCommand,
};

const MODES: [&str; 3] = ["accept-edits", "auto", "plan"];

/// Flags that hand agy a prompt or switch it into a scripted mode:
/// print mode and its stream/schema companions, and `-i`, whose value is
/// a first prompt typed by something other than the person at the TUI.
const PROGRAMMATIC_FLAGS: [&str; 9] = [
    "p",
    "print",
    "prompt",
    "i",
    "prompt-interactive",
    "input-format",
    "output-format",
    "json-schema",
    "print-timeout",
];

/// Refuse argv that would make hyprpilot drive agy rather than start it
/// for a person to type into. agy parses flags with Go's `flag` package,
/// so `-print`, `--p` and `-p=x` are all `-p`: names are compared with
/// both dashes and any `=value` stripped. `acp` is the protocol server a
/// client drives.
pub(crate) fn refuse_programmatic(args: &[String]) -> Result<()> {
    for arg in args {
        let name = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'));
        let refused = match name {
            Some(name) => PROGRAMMATIC_FLAGS.contains(&name.split('=').next().unwrap_or(name)),
            None => arg == "acp",
        };
        if refused {
            bail!(
                "antigravity profiles launch interactively only: `{arg}` would hand agy a prompt or drive it, \
                 which Google's terms forbid a tool doing on a consumer sign-in"
            );
        }
    }

    Ok(())
}

pub(super) fn known_modes() -> Vec<&'static str> {
    MODES.to_vec()
}

pub(super) fn build_antigravity(
    resolved: &ResolvedProfile,
    system_prompt: Option<&str>,
    mcp_defs: &[MCPDefinition],
    provider_args: Vec<String>,
    prompt: Option<&str>,
    resume: Option<&Resume>,
    harness: Option<&HarnessProjection>,
) -> Result<SpawnCommand> {
    if harness.is_some() {
        bail!(
            "antigravity profiles cannot be driven by the hyprpilot harness: Google's terms forbid another agent \
             driving `agy` on a consumer sign-in. Launch the profile interactively instead"
        );
    }
    if prompt.is_some() {
        bail!(
            "antigravity profiles launch interactively only: Google's terms forbid wrapping headless `agy -p` \
             on a consumer sign-in. Drop --prompt/--file/piped stdin, or run `agy -p` yourself with an API key"
        );
    }
    let mut command = base_command(resolved);
    let detect_args = combined_args(&command.args, &provider_args);
    refuse_programmatic(&detect_args)?;

    let resume_passed = has_flag(&detect_args, "--continue", Some("-c"))
        || has_flag(&detect_args, "--conversation", None)
        || has_flag(&detect_args, "--resume", Some("-r"));
    match resume {
        Some(Resume::Picker) => bail!(
            "agy has no session picker flag: use `/resume` inside agy, resume the most recent with \
             `--resume-last`, or name one with `--resume=<conversation-id>`"
        ),
        Some(_) if resume_passed => {}
        Some(Resume::Last) => command.args.push("--continue".into()),
        Some(Resume::Session(id)) => {
            command.args.push("--conversation".into());
            command.args.push(id.clone());
        }
        None => {}
    }

    for (flag, value) in [
        ("--model", resolved.model.as_deref()),
        ("--effort", resolved.effort.as_deref()),
        ("--mode", resolved.mode.as_deref()),
    ] {
        if let Some(value) = value {
            if !has_flag(&detect_args, flag, None) {
                command.args.push(flag.into());
                command.args.push(value.into());
            }
        }
    }

    let servers = mcp_servers(mcp_defs);
    let mut files: Vec<(&str, String)> = Vec::new();
    if let Some(prompt) = system_prompt.filter(|prompt| !prompt.is_empty()) {
        files.push(("AGENTS.md", prompt.to_string()));
    }
    if !servers.is_empty() {
        files.push((
            ".agents/mcp_config.json",
            serde_json::to_string(&json!({ "mcpServers": servers }))?,
        ));
    }
    if !files.is_empty() {
        let borrowed: Vec<(&str, &str)> = files.iter().map(|(path, body)| (*path, body.as_str())).collect();
        // By directory, like claude's by-path config: the MCP JSON carries
        // expanded header secrets and argv is world-readable.
        let workspace = super::temp::write_launch_temp_dir("agy --add-dir", &borrowed)?;
        command.args.push("--add-dir".into());
        command.args.push(workspace.path().to_string_lossy().into_owned());
        command.temp_config = Some(workspace);
    }

    let allow = approval_rules(mcp_defs);
    if !allow.is_empty() {
        if has_flag(&detect_args, "--settings", None) {
            tracing::warn!("cli spawn: a hand-passed --settings replaces the generated agy MCP allow rules");
        } else {
            command.args.push("--settings".into());
            command
                .args
                .push(json!({ "permissions": { "allow": allow } }).to_string());
        }
    }

    command.args.extend(provider_args);

    Ok(command)
}

/// The `mcpServers` map agy reads from `mcp_config.json`. Remote servers
/// must be Streamable HTTP; agy refuses legacy SSE, so those are skipped.
fn mcp_servers(defs: &[MCPDefinition]) -> Map<String, Value> {
    mcp_transports(defs, "antigravity")
        .filter_map(|(def, transport)| {
            let mut entry = match transport {
                McpTransport::Stdio { command, args, env, .. } => json!({
                    "command": command.to_string_lossy(),
                    "args": args,
                    "env": env.into_iter().map(|(k, v)| (k, Value::String(v))).collect::<Map<_, _>>(),
                }),
                McpTransport::Http { url, headers, .. } => json!({
                    "serverUrl": url,
                    "headers": headers.into_iter().map(|(k, v)| (k, Value::String(v))).collect::<Map<_, _>>(),
                }),
                McpTransport::Sse { .. } => {
                    tracing::warn!(name = %def.name, "cli spawn: agy supports no legacy SSE MCP transport; skipping");
                    return None;
                }
            };
            let visibility = visibility(def);
            let object = entry.as_object_mut().expect("built as an object above");
            match visibility.enabled {
                Some(enabled) if enabled.is_empty() => {
                    object.insert("disabled".into(), Value::Bool(true));
                }
                Some(enabled) => {
                    object.insert("enabledTools".into(), json!(enabled));
                }
                None => {}
            }
            if !visibility.disabled.is_empty() {
                object.insert("disabledTools".into(), json!(visibility.disabled));
            }

            Some((def.name.clone(), entry))
        })
        .collect()
}

#[derive(Debug, Default)]
struct Visibility {
    /// `Some(empty)` hides every tool. agy does not document what an
    /// empty `enabledTools` means, so that case disables the server.
    enabled: Option<BTreeSet<String>>,
    disabled: BTreeSet<String>,
}

/// `includeTools` / `excludeTools` / `autoRejectTools` as agy's exact-name
/// `enabledTools` / `disabledTools`. A rejected tool is hidden, as on
/// codex, because agy's deny rules live only in its own settings file.
fn visibility(def: &MCPDefinition) -> Visibility {
    let mut visibility = Visibility::default();

    if let Some(include) = def.hyprpilot.include_tools.as_ref() {
        let mut enabled = BTreeSet::new();
        let mut all_tools = false;
        for pattern in include {
            match mcp_leaf_pattern(&def.name, pattern) {
                Some("*") => all_tools = true,
                Some(leaf) if is_exact_tool_name(leaf) => {
                    enabled.insert(leaf.to_string());
                }
                Some(leaf) => tracing::warn!(
                    server = %def.name,
                    pattern = %leaf,
                    "cli spawn: skipping agy includeTools glob; enabledTools takes exact tool names only"
                ),
                None => {}
            }
        }
        if !all_tools {
            visibility.enabled = Some(enabled);
        }
    }

    for pattern in def
        .hyprpilot
        .exclude_tools
        .iter()
        .chain(&def.hyprpilot.auto_reject_tools)
    {
        match mcp_leaf_pattern(&def.name, pattern) {
            Some("*") => {
                visibility.enabled = Some(BTreeSet::new());
                visibility.disabled.clear();
            }
            Some(_) if visibility.enabled.as_ref().is_some_and(BTreeSet::is_empty) => {}
            Some(leaf) if is_exact_tool_name(leaf) => {
                visibility.disabled.insert(leaf.to_string());
            }
            Some(leaf) => tracing::warn!(
                server = %def.name,
                pattern = %leaf,
                "cli spawn: skipping agy reject/exclude glob; disabledTools takes exact tool names only"
            ),
            None => {}
        }
    }

    visibility
}

/// `autoAcceptTools` as `mcp(<server>/<tool>)` allow rules. agy documents
/// `*` as the whole-server wildcard and nothing finer, so other globs are
/// skipped rather than guessed at.
fn approval_rules(defs: &[MCPDefinition]) -> Vec<String> {
    let mut rules = Vec::new();
    for def in defs {
        if visibility(def).enabled.as_ref().is_some_and(BTreeSet::is_empty) {
            continue;
        }
        for pattern in &def.hyprpilot.auto_accept_tools {
            match mcp_leaf_pattern(&def.name, pattern) {
                Some(leaf) if leaf == "*" || is_exact_tool_name(leaf) => {
                    rules.push(format!("mcp({}/{leaf})", def.name));
                }
                Some(leaf) => tracing::warn!(
                    server = %def.name,
                    pattern = %leaf,
                    "cli spawn: skipping agy autoAcceptTools glob; permission rules take a tool name or `*`"
                ),
                None => {}
            }
        }
    }

    rules
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AgentProvider;
    use crate::spawn::providers::build_command;
    use crate::spawn::providers::fixtures::*;

    fn agy_command(
        resolved: &ResolvedProfile,
        system_prompt: Option<&str>,
        mcp_defs: &[MCPDefinition],
        provider_args: Vec<String>,
        resume: Option<&Resume>,
    ) -> Result<SpawnCommand> {
        build_command(resolved, system_prompt, mcp_defs, provider_args, None, resume, None)
    }

    #[test]
    fn projects_model_effort_and_mode_as_flags() {
        let command = agy_command(&resolved(AgentProvider::Antigravity), None, &[], vec![], None).unwrap();

        assert_eq!(
            command.args,
            ["--model", "provider/model-a", "--effort", "high", "--mode", "plan"]
        );
        assert!(command.temp_config.is_none());
    }

    #[test]
    fn a_hand_passed_flag_suppresses_the_generated_one() {
        let command = agy_command(
            &resolved(AgentProvider::Antigravity),
            None,
            &[],
            vec!["--mode".into(), "auto".into()],
            None,
        )
        .unwrap();

        assert_eq!(
            command.args,
            ["--model", "provider/model-a", "--effort", "high", "--mode", "auto"]
        );
    }

    #[test]
    fn refuses_a_headless_prompt_and_the_harness() {
        let resolved = resolved(AgentProvider::Antigravity);
        let headless = build_command(&resolved, None, &[], vec![], Some("go"), None, None).unwrap_err();
        assert!(headless.to_string().contains("interactively only"), "{headless}");
        let forwarded =
            build_command(&resolved, None, &[], vec!["-p".into(), "go".into()], None, None, None).unwrap_err();
        assert!(forwarded.to_string().contains("interactively only"), "{forwarded}");

        let harness = build_command(
            &resolved,
            None,
            &[],
            vec![],
            None,
            None,
            Some(&HarnessProjection {
                structured_output: true,
            }),
        )
        .unwrap_err();
        assert!(harness.to_string().contains("harness"), "{harness}");
    }

    /// Go's `flag` package reads `-print`, `--p` and `-p=x` as `-p`.
    #[test]
    fn refuses_every_spelling_of_a_prompt_or_scripted_mode() {
        for args in [
            vec!["-p", "x"],
            vec!["-print"],
            vec!["--p"],
            vec!["-p=x"],
            vec!["--prompt=x"],
            vec!["-i", "x"],
            vec!["--prompt-interactive", "x"],
            vec!["--input-format", "stream-json"],
            vec!["--output-format=json"],
            vec!["acp"],
        ] {
            let args: Vec<String> = args.into_iter().map(str::to_string).collect();
            assert!(refuse_programmatic(&args).is_err(), "{args:?} must be refused");
        }
        let allowed: Vec<String> = ["--model", "m", "-c", "--mode=auto", "--add-dir", "/x"]
            .into_iter()
            .map(str::to_string)
            .collect();
        refuse_programmatic(&allowed).unwrap();
    }

    #[test]
    fn projects_resume_and_refuses_the_picker() {
        let resolved = resolved_with_mode(AgentProvider::Antigravity, None);
        let mut resolved = resolved;
        resolved.model = None;
        resolved.effort = None;

        let last = agy_command(&resolved, None, &[], vec![], Some(&Resume::Last)).unwrap();
        assert_eq!(last.args, ["--continue"]);
        let session = agy_command(&resolved, None, &[], vec![], Some(&Resume::Session("c-1".into()))).unwrap();
        assert_eq!(session.args, ["--conversation", "c-1"]);
        assert!(agy_command(&resolved, None, &[], vec![], Some(&Resume::Picker)).is_err());
        let hand = agy_command(
            &resolved,
            None,
            &[],
            vec!["-r".into(), "c-2".into()],
            Some(&Resume::Last),
        )
        .unwrap();
        assert_eq!(hand.args, ["-r", "c-2"]);
    }

    #[test]
    fn mcp_and_system_prompt_ride_an_owner_only_add_dir_workspace() {
        let _guard = env_test_guard();
        std::env::set_var("NVIM_GITHUB", "secret-token");
        let command = agy_command(
            &resolved_with_mode(AgentProvider::Antigravity, None),
            Some("be terse"),
            &[mcp_def(), remote_mcp_def_with_headers()],
            vec![],
            None,
        )
        .unwrap();
        std::env::remove_var("NVIM_GITHUB");

        let at = command.args.iter().position(|arg| arg == "--add-dir").unwrap();
        let dir = std::path::PathBuf::from(&command.args[at + 1]);
        assert!(!command.args.iter().any(|arg| arg.contains("secret-token")));
        assert_eq!(command.temp_config.as_ref().unwrap().path(), dir);
        assert_eq!(std::fs::read_to_string(dir.join("AGENTS.md")).unwrap(), "be terse");

        let config: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join(".agents/mcp_config.json")).unwrap()).unwrap();
        let servers = &config["mcpServers"];
        assert_eq!(servers["hyprpilot-nvim"]["command"], "uvx");
        assert_eq!(servers["github"]["serverUrl"], "https://example.test/mcp");
        assert_eq!(servers["github"]["headers"]["Authorization"], "Bearer secret-token");
    }

    #[test]
    fn tool_policy_projects_visibility_and_approval() {
        let mut def = mcp_def_with_permissions();
        def.hyprpilot.auto_accept_tools = vec!["read_file".into(), "list_*".into()];
        def.hyprpilot.auto_reject_tools = vec!["delete_file".into()];
        let command = agy_command(
            &resolved_with_mode(AgentProvider::Antigravity, None),
            None,
            &[def],
            vec![],
            None,
        )
        .unwrap();

        let at = command.args.iter().position(|arg| arg == "--settings").unwrap();
        let settings: Value = serde_json::from_str(&command.args[at + 1]).unwrap();
        assert_eq!(settings["permissions"]["allow"], json!(["mcp(filesystem/read_file)"]));

        let dir = command.temp_config.as_ref().unwrap().path();
        let config: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join(".agents/mcp_config.json")).unwrap()).unwrap();
        assert_eq!(
            config["mcpServers"]["filesystem"]["disabledTools"],
            json!(["delete_file"])
        );
    }

    #[test]
    fn an_empty_include_list_disables_the_server_and_grants_nothing() {
        let mut def = mcp_def();
        def.hyprpilot.include_tools = Some(Vec::new());
        def.hyprpilot.auto_accept_tools = vec!["*".into()];
        let command = agy_command(
            &resolved_with_mode(AgentProvider::Antigravity, None),
            None,
            &[def],
            vec![],
            None,
        )
        .unwrap();

        assert!(!command.args.iter().any(|arg| arg == "--settings"));
        let dir = command.temp_config.as_ref().unwrap().path();
        let config: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join(".agents/mcp_config.json")).unwrap()).unwrap();
        assert_eq!(config["mcpServers"]["hyprpilot-nvim"]["disabled"], true);
    }
}
