//! The per-account model listing cache under `paths::cache_dir()/models`.
//!
//! Keyed by the vendor, its command and args, and the RAW values of the
//! env vars that pick an account, read from the profile's own config rather than
//! the process env — so the launcher, completion and the harness sidecar,
//! which see different process envs, all address the same file.

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::UpstreamModel;
use crate::resolve::profile::ResolvedProfile;

/// The env vars that move a vendor's account or config; anything else in
/// a profile's env cannot change what its vendor lists.
const ACCOUNT_ENV: [&str; 6] = [
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "OPENCODE_CONFIG_DIR",
    "OPENCODE_DB",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Entry {
    pub fetched_at: jiff::Timestamp,
    pub models: Vec<UpstreamModel>,
    /// Set when the last listing failed; `models` then still holds the
    /// list from before the failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Entry {
    pub(super) fn listed(models: Vec<UpstreamModel>) -> Self {
        Self::listed_at(jiff::Timestamp::now(), models)
    }

    pub(super) fn failed(models: Vec<UpstreamModel>, err: &anyhow::Error) -> Self {
        Self::failed_at(jiff::Timestamp::now(), models, &format!("{err:#}"))
    }

    pub(super) fn listed_at(fetched_at: jiff::Timestamp, models: Vec<UpstreamModel>) -> Self {
        Self {
            fetched_at,
            models,
            error: None,
        }
    }

    pub(super) fn failed_at(fetched_at: jiff::Timestamp, models: Vec<UpstreamModel>, error: &str) -> Self {
        Self {
            fetched_at,
            models,
            error: Some(error.to_string()),
        }
    }

    /// A clock that moved backwards reads as fresh rather than stale.
    pub(super) fn age(&self, now: jiff::Timestamp) -> Duration {
        Duration::try_from(now.duration_since(self.fetched_at)).unwrap_or_default()
    }
}

pub(super) fn key(resolved: &ResolvedProfile) -> String {
    let mut hasher = Sha256::new();
    hasher.update(resolved.agent.provider.wire_id());
    hasher.update([0]);
    hasher.update(&resolved.agent.command);
    // agy picks its account by flag (`--gemini_dir`), not env.
    for arg in &resolved.agent.args {
        hasher.update([0]);
        hasher.update(arg);
    }
    for name in ACCOUNT_ENV {
        if let Some(value) = resolved.agent.env.get(name) {
            hasher.update([0]);
            hasher.update(name);
            hasher.update(b"=");
            hasher.update(value);
        }
    }

    hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

fn path(key: &str) -> PathBuf {
    crate::paths::cache_dir().join("models").join(format!("{key}.json"))
}

/// A missing or unreadable entry is simply no cache.
pub(super) fn read(key: &str) -> Option<Entry> {
    let body = std::fs::read_to_string(path(key)).ok()?;
    serde_json::from_str(&body)
        .inspect_err(|err| tracing::warn!(%err, "templates: ignoring an unreadable model cache"))
        .ok()
}

/// Best-effort: a cache that cannot be written only costs a re-listing.
/// Written to a sibling temp file and renamed, so a concurrent launch
/// reads the old entry or the new one, never half of one.
pub(super) fn write(key: &str, entry: &Entry) {
    let path = path(key);
    let result = (|| -> anyhow::Result<()> {
        let dir = path.parent().expect("cache path has a parent");
        std::fs::create_dir_all(dir)?;
        let temp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&temp, entry)?;
        temp.persist(&path)?;
        Ok(())
    })();
    if let Err(err) = result {
        tracing::warn!(%err, path = %path.display(), "templates: could not write the model cache");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AgentProvider;
    use crate::spawn::providers::fixtures::resolved;

    #[test]
    fn the_key_follows_account_env_and_ignores_the_rest() {
        let base = resolved(AgentProvider::ClaudeCode);
        let mut noisy = base.clone();
        noisy.agent.env.insert("TMUX_PANE".into(), "%3".into());
        let mut other_account = base.clone();
        other_account
            .agent
            .env
            .insert("CLAUDE_CONFIG_DIR".into(), "~/.claude-work".into());

        assert_eq!(key(&base), key(&noisy));
        assert_ne!(key(&base), key(&other_account));
        assert_ne!(key(&base), key(&resolved(AgentProvider::Codex)));
        let mut other_dir = base.clone();
        other_dir.agent.args = vec!["--gemini_dir".into(), "~/.gemini-laravel".into()];
        assert_ne!(key(&base), key(&other_dir));
    }
}
