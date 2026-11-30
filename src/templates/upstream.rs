//! Per-vendor model listing, under the template profile's own command and
//! env so the listing comes from the account the profiles will launch.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::AgentProvider;
use crate::resolve::profile::ResolvedProfile;
use crate::spawn::providers::{base_command, SpawnCommand};

const LIST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UpstreamModel {
    pub id: String,
    #[serde(default)]
    pub efforts: Vec<String>,
    /// Claude's model family (`opus`), which names the model the way its
    /// aliases do; other vendors report none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
}

impl UpstreamModel {
    /// The id after its last `/`: `kilic/kilic.dev/cheap` names `cheap`.
    pub(crate) fn name(&self) -> &str {
        self.id.rsplit('/').next().unwrap_or(&self.id)
    }

    pub(crate) fn family(&self) -> &str {
        self.family.as_deref().unwrap_or_else(|| self.name())
    }
}

pub(super) fn list(resolved: &ResolvedProfile) -> Result<Vec<UpstreamModel>> {
    let command = base_command(resolved);
    match resolved.agent.provider {
        AgentProvider::ClaudeCode => {
            let dir = command
                .env
                .get("CLAUDE_CONFIG_DIR")
                .cloned()
                .or_else(|| std::env::var("CLAUDE_CONFIG_DIR").ok())
                .map_or_else(
                    || crate::paths::base().home_dir().join(".claude"),
                    |dir| crate::paths::resolve_user(&dir),
                );
            let catalog = newest_catalog(&dir.join("cache/model-catalog")).with_context(|| {
                format!(
                    "no Claude Code model catalog under {}: run `CLAUDE_CONFIG_DIR={} claude` once",
                    dir.display(),
                    dir.display()
                )
            })?;
            let body = std::fs::read_to_string(&catalog).with_context(|| format!("read {}", catalog.display()))?;
            parse_claude(&serde_json::from_str(&body).with_context(|| format!("parse {}", catalog.display()))?)
        }
        AgentProvider::Codex => parse_codex(&serde_json::from_str(&run(&command, &["debug", "models"])?)?),
        // `--standalone`, or the listing attaches to (or starts) opencode's
        // shared background service, which carries some other client's env.
        AgentProvider::OpenCode => Ok(parse_opencode(&run(&command, &["models", "--standalone"])?)),
        AgentProvider::Amp => bail!("amp templates are not supported: hyprpilot does not project `model` for amp"),
    }
}

/// The newest `*-cc.json` (Claude Code's surface; `*.badges.json` sits
/// beside it): one per account the config dir has seen.
fn newest_catalog(dir: &Path) -> Result<PathBuf> {
    std::fs::read_dir(dir)?
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.ends_with("-cc.json"))
        })
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .max_by_key(|(modified, _)| *modified)
        .map(|(_, path)| path)
        .ok_or_else(|| anyhow!("no *-cc.json in {}", dir.display()))
}

/// Claude Code's own, undocumented catalog; pinned by the fixture below.
/// Only the `main` section — what its own `/model` picker offers — so a
/// family names one model, not every past version of it.
fn parse_claude(catalog: &Value) -> Result<Vec<UpstreamModel>> {
    let models = catalog
        .pointer("/catalog/config/models")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Claude Code model catalog has no catalog.config.models"))?;

    Ok(models
        .iter()
        .filter(|model| model.get("section").and_then(Value::as_str) == Some("main"))
        .filter_map(|model| {
            Some(UpstreamModel {
                id: model.get("id")?.as_str()?.to_string(),
                efforts: strings(model.pointer("/runtime/effort_levels")),
                family: model
                    .pointer("/runtime/family")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            })
        })
        .collect())
}

/// `codex debug models`; `hide` entries are internal (auto-review, reserve).
fn parse_codex(listing: &Value) -> Result<Vec<UpstreamModel>> {
    let models = listing
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("`codex debug models` printed no models array"))?;

    Ok(models
        .iter()
        .filter(|model| model.get("visibility").and_then(Value::as_str) == Some("list"))
        .filter_map(|model| {
            Some(UpstreamModel {
                id: model.get("slug")?.as_str()?.to_string(),
                efforts: model
                    .get("supported_reasoning_levels")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|level| level.get("effort")?.as_str().map(str::to_string))
                    .collect(),
                family: None,
            })
        })
        .collect())
}

/// `opencode models`: one `provider/model` per line, no effort levels.
fn parse_opencode(listing: &str) -> Vec<UpstreamModel> {
    listing
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|id| UpstreamModel {
            id: id.to_string(),
            efforts: Vec::new(),
            family: None,
        })
        .collect()
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str().map(str::to_string))
        .collect()
}

/// Run the vendor with `args` under the profile's env and cwd, bounded by
/// [`LIST_TIMEOUT`] — a launch waits on this, so a hung vendor must not
/// hang it. stdout and stderr drain on threads so a full pipe cannot stall
/// the child before the deadline.
fn run(command: &SpawnCommand, args: &[&str]) -> Result<String> {
    let label = format!("{} {}", command.program, args.join(" "));
    let mut process = Command::new(&command.program);
    process
        .args(args)
        .envs(&command.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = command.cwd() {
        process.current_dir(cwd);
    }
    let mut child = process.spawn().with_context(|| format!("start `{label}`"))?;
    let drain = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut out = String::new();
            pipe.read_to_string(&mut out).map(|_| out)
        })
    };
    let stdout = drain(Box::new(child.stdout.take().expect("piped")));
    let stderr = drain(Box::new(child.stderr.take().expect("piped")));

    let deadline = Instant::now() + LIST_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill().ok();
            child.wait().ok();
            bail!("`{label}` did not finish within {}s", LIST_TIMEOUT.as_secs());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let stdout = stdout
        .join()
        .map_err(|_| anyhow!("`{label}` stdout reader panicked"))??;
    let stderr = stderr
        .join()
        .map_err(|_| anyhow!("`{label}` stderr reader panicked"))??;
    if !status.success() {
        bail!("`{label}` exited {status}: {}", stderr.trim());
    }

    Ok(stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape Claude Code 2.1.332 writes (trimmed): `effort_levels` is
    /// `null` for a model without effort, and past versions sit in the
    /// `overflow` section.
    #[test]
    fn parses_the_main_section_of_the_claude_catalog() {
        let catalog = serde_json::json!({
            "version": 2,
            "catalog": { "surface": "cc", "config": { "models": [
                { "id": "claude-opus-5-5", "section": "main", "runtime": { "family": "opus", "effort_levels": ["low", "max"] } },
                { "id": "claude-haiku-5-5", "section": "main", "runtime": { "family": "haiku", "effort_levels": null } },
                { "id": "claude-opus-4-8", "section": "overflow", "runtime": { "family": "opus", "effort_levels": ["low"] } },
            ] } }
        });

        let models = parse_claude(&catalog).unwrap();

        let summary: Vec<(&str, &str, usize)> = models
            .iter()
            .map(|m| (m.id.as_str(), m.family(), m.efforts.len()))
            .collect();
        assert_eq!(
            summary,
            [("claude-opus-5-5", "opus", 2), ("claude-haiku-5-5", "haiku", 0)]
        );
        assert!(parse_claude(&serde_json::json!({ "version": 3 })).is_err());
    }

    #[test]
    fn parses_codex_and_drops_hidden_models() {
        let listing = serde_json::json!({ "models": [
            { "slug": "gpt-6-luna", "visibility": "list", "supported_reasoning_levels": [{ "effort": "low" }, { "effort": "high" }] },
            { "slug": "codex-auto-review", "visibility": "hide", "supported_reasoning_levels": [] },
        ] });

        let models = parse_codex(&listing).unwrap();

        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "gpt-6-luna");
        assert_eq!(models[0].efforts, ["low", "high"]);
    }

    /// `{name}` drops the provider path so `kilic/kilic.dev/cheap` names
    /// `cheap`; `{family}` falls back to it where the vendor has none.
    #[test]
    fn parses_opencode_lines_and_names_them_by_their_last_segment() {
        let models = parse_opencode("kilic/kilic.dev/cheap\n\n  ollama/qwen3  \n");

        let names: Vec<(&str, &str, &str)> = models.iter().map(|m| (m.id.as_str(), m.name(), m.family())).collect();
        assert_eq!(
            names,
            [
                ("kilic/kilic.dev/cheap", "cheap", "cheap"),
                ("ollama/qwen3", "qwen3", "qwen3")
            ]
        );
    }

    #[test]
    fn the_newest_claude_catalog_wins_and_badges_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("a-cc.json");
        let new = dir.path().join("b-cc.json");
        std::fs::write(&old, "{}").unwrap();
        std::fs::write(dir.path().join("z-cc.badges.json"), "{}").unwrap();
        std::fs::write(&new, "{}").unwrap();
        let past = std::time::SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(past)
            .unwrap();

        assert_eq!(newest_catalog(dir.path()).unwrap(), new);
    }

    #[test]
    fn run_returns_stdout_and_reports_stderr_on_failure() {
        let command = SpawnCommand {
            program: "sh".into(),
            args: vec![],
            env: Default::default(),
            cwd: None,
            stdin_prompt: None,
            temp_config: None,
        };
        let out = run(&command, &["-c", "echo ok"]).unwrap();
        assert_eq!(out.trim(), "ok");
        let err = run(&command, &["-c", "echo nope >&2; exit 3"]).unwrap_err();
        assert!(err.to_string().contains("nope"), "{err}");
    }
}
