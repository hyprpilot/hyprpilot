//! Launch-scoped temp-config lifecycle + reaper — a 0600 file for a
//! vendor that takes a config path, or a 0700 directory for one that
//! reads its config from a folder (antigravity's `--add-dir`).
//!
//! Claude's `--mcp-config` takes a PATH, and the JSON that path points
//! at carries expanded MCP header secrets (bearer tokens). Writing it
//! to an owner-only (0600) temp file keeps those secrets out of the
//! world-readable `/proc/<pid>/cmdline` argv an inline `--mcp-config
//! <json>` would expose. The file is a [`TempConfig`] guard that unlinks
//! it on drop, so a launch that WAITS on its child (the harness, the
//! headless spawn path) removes it at teardown. An `exec()` runs no
//! destructor, so a bare launch leaves it for the vendor CLI to read —
//! hence the reaper that sweeps stale orphans before each write.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Write a launch-scoped config to an owner-only (0600) temp file and
/// return the guard that owns it. Keeps expanded MCP header secrets (bearer tokens)
/// out of the world-readable `/proc/<pid>/cmdline` argv that an inline
/// `--mcp-config <json>` would expose. The file is created 0600 from
/// the start via `OpenOptionsExt::mode` (not a chmod-after-write race),
/// so it is never briefly world-readable. The guard must outlive the
/// vendor's read of the path: whoever runs the child holds it until
/// the child exits.
pub(crate) fn write_launch_temp_config(label: &str, config: &str) -> Result<TempConfig> {
    use std::io::Write;

    // The launcher `exec()`s, so it never unlinks the file it just
    // wrote — the vendor CLI reads the path afterwards. On long-lived
    // systems those per-launch configs accumulate, so reap stale ones
    // before writing the new file (K-750 item 7).
    reap_stale_temp_configs();

    let path = launch_temp_path("mcp", ".json");
    let mut file = create_owner_only(&path)
        .with_context(|| format!("{label}: create owner-only temp config at {}", path.display()))?;
    let guard = TempConfig(path);
    file.write_all(config.as_bytes())
        .with_context(|| format!("{label}: write temp config at {}", guard.path().display()))?;

    Ok(guard)
}

/// Write a launch-scoped DIRECTORY of owner-only files, for a vendor
/// that reads its config from a folder rather than a path flag. The
/// directory is 0700 and each file 0600 from creation, for the same
/// bearer-token reason as [`write_launch_temp_config`]; `files` are
/// paths relative to the directory.
pub(crate) fn write_launch_temp_dir(label: &str, files: &[(&str, &str)]) -> Result<TempConfig> {
    use std::io::Write;

    reap_stale_temp_configs();

    let path = launch_temp_path("workspace", "");
    create_owner_only_dir(&path)
        .with_context(|| format!("{label}: create owner-only temp dir at {}", path.display()))?;
    let guard = TempConfig(path);
    for (relative, contents) in files {
        let file_path = guard.path().join(relative);
        if let Some(parent) = file_path.parent().filter(|parent| !parent.exists()) {
            create_owner_only_dir(parent)
                .with_context(|| format!("{label}: create owner-only dir at {}", parent.display()))?;
        }
        create_owner_only(&file_path)
            .and_then(|mut file| file.write_all(contents.as_bytes()))
            .with_context(|| format!("{label}: write {}", file_path.display()))?;
    }

    Ok(guard)
}

fn create_owner_only(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }

    options.open(path)
}

fn create_owner_only_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }

    builder.create(path)
}

/// Remove a launch temp entry, file or directory alike.
fn remove_launch_temp(path: &Path) -> std::io::Result<()> {
    if path.symlink_metadata()?.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

/// A launch-scoped temp config file or directory, removed when dropped.
#[derive(Debug)]
pub(crate) struct TempConfig(PathBuf);

impl TempConfig {
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempConfig {
    fn drop(&mut self) {
        match remove_launch_temp(&self.0) {
            Ok(()) => tracing::debug!(path = %self.0.display(), "cli: removed launch temp config"),
            Err(err) => tracing::debug!(%err, path = %self.0.display(), "cli: removing launch temp config failed"),
        }
    }
}

/// Age past which an orphaned launch-scoped MCP temp config is fair
/// game to reap. Comfortably longer than any real agent session, so a
/// live vendor never has its `--mcp-config` file yanked out from under
/// it, while genuinely abandoned files (a launch that outlived a
/// reboot's tmp survival) still get cleaned up.
const STALE_TEMP_CONFIG_TTL: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Best-effort reap of orphaned launch temp configs and directories
/// older than [`STALE_TEMP_CONFIG_TTL`]. Every failure — unreadable
/// dir, un-stat-able entry, unlink error — logs at `debug` and is
/// swallowed: reaping must NEVER abort a launch. Called before each
/// write so the temp dir doesn't grow unbounded across the launcher's
/// `exec()`-and-never-clean-up lifecycle.
fn reap_stale_temp_configs() {
    let dir = std::env::temp_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) => {
            tracing::debug!(%err, dir = %dir.display(), "cli: temp reaper: read_dir failed; skipping");
            return;
        }
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !is_reapable_temp_config(name) {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age >= STALE_TEMP_CONFIG_TTL);
        if !stale {
            continue;
        }
        let path = entry.path();
        match remove_launch_temp(&path) {
            Ok(()) => tracing::debug!(path = %path.display(), "cli: temp reaper: removed stale launch temp entry"),
            Err(err) => tracing::debug!(%err, path = %path.display(), "cli: temp reaper: remove failed; skipping"),
        }
    }
}

/// A name matches a launch temp entry: `hyprpilot-mcp-<pid>-<nanos>.json`
/// from [`write_launch_temp_config`] or `hyprpilot-workspace-<pid>-<nanos>`
/// from [`write_launch_temp_dir`].
fn is_reapable_temp_config(name: &str) -> bool {
    (name.starts_with("hyprpilot-mcp-") && name.ends_with(".json")) || name.starts_with("hyprpilot-workspace-")
}

/// A per-launch unique temp path under the OS temp dir. The `(pid,
/// nanos)` pair makes collisions between concurrent launches
/// vanishingly unlikely, and `create_new` on the open turns any
/// residual collision into a hard error rather than a clobber.
fn launch_temp_path(kind: &str, suffix: &str) -> PathBuf {
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    std::env::temp_dir().join(format!("hyprpilot-{kind}-{}-{nanos}{suffix}", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reapable_predicate_matches_only_launch_temp_entries() {
        assert!(is_reapable_temp_config("hyprpilot-mcp-123-456.json"));
        assert!(!is_reapable_temp_config("hyprpilot-mcp-123-456.txt"));
        assert!(is_reapable_temp_config("hyprpilot-workspace-123-456"));
        assert!(!is_reapable_temp_config("hyprpilot-other-123.json"));
        assert!(!is_reapable_temp_config("unrelated.json"));
    }

    #[test]
    fn reaper_removes_stale_configs_but_keeps_fresh() {
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        let dir = std::env::temp_dir();
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let stale = dir.join(format!(
            "hyprpilot-mcp-reaptest-stale-{}-{nanos}.json",
            std::process::id()
        ));
        let fresh = dir.join(format!(
            "hyprpilot-mcp-reaptest-fresh-{}-{nanos}.json",
            std::process::id()
        ));

        let file = std::fs::File::create(&stale).expect("create stale temp");
        file.set_modified(SystemTime::now() - Duration::from_secs(25 * 60 * 60))
            .expect("backdate stale temp");
        drop(file);
        std::fs::File::create(&fresh).expect("create fresh temp");

        reap_stale_temp_configs();

        assert!(!stale.exists(), "a >24h stale MCP config must be reaped");
        assert!(fresh.exists(), "a fresh MCP config must survive the reaper");

        let _ = std::fs::remove_file(&stale);
        let _ = std::fs::remove_file(&fresh);
    }

    #[test]
    fn temp_config_is_owner_only_and_unlinked_on_drop() {
        let config = write_launch_temp_config("test", "{}").unwrap();
        let path = config.path().to_path_buf();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }

        drop(config);

        assert!(!path.exists(), "dropping the guard must remove the temp config");
    }

    #[test]
    fn temp_dir_is_owner_only_and_removed_on_drop() {
        let dir = write_launch_temp_dir("test", &[("AGENTS.md", "rules"), (".agents/mcp_config.json", "{}")]).unwrap();
        let path = dir.path().to_path_buf();
        assert_eq!(std::fs::read_to_string(path.join("AGENTS.md")).unwrap(), "rules");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o700);
            assert_eq!(mode(&path.join(".agents")), 0o700);
            assert_eq!(mode(&path.join(".agents/mcp_config.json")), 0o600);
        }

        drop(dir);

        assert!(!path.exists(), "dropping the guard must remove the whole temp dir");
    }
}
