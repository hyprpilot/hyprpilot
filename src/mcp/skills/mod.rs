//! Skill loader — parses every `SKILL.md` bundle under each configured
//! root, at any depth, and exposes them via `SkillsRegistry`.
//! Rescans are driven by `crate::watch` (the MCP server watches every
//! root) and forced by its `reload` tool. Watching was once dropped
//! because editor and git noise out-ran the debouncer; what makes it
//! viable now is the DIFF rather than a better filter — a rescan that
//! moved nothing announces nothing, so a temp file costs one pass over
//! an already-current tree and nothing on the wire.
//!
//! Lives under `mcp/` because everything it feeds exists for the
//! skills server, which serves these bundles as MCP resources and
//! tools. `resolve` builds a registry per launch for exactly one
//! reason: the skills server is the only in-tree server also gated on
//! CONTENT, so the launcher has to know whether there is anything to
//! serve before injecting it.

/// Per-request slug filter the HTTP transport reads from request headers.
#[cfg(any(feature = "http", test))]
pub mod filter;
mod loader;
pub(crate) use loader::split_frontmatter;
pub mod prompts;
/// Wire-shape projection for the MCP skills server — kept beside the
/// loader because it reads the frontmatter the loader parsed, and
/// named `wire_*` so the MCP-facing half stays visibly distinct from
/// the launcher-facing registry.
pub mod wire_files;
pub mod wire_metadata;
pub mod wire_references;
pub mod wire_time;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};
use yaml_serde::Value as YamlValue;

/// A skill's path within its root: the `/`-joined directories leading to
/// its `SKILL.md`, so `git-commit` for a top-level skill and
/// `acme/billing/refunds` for a nested one. It is the skill's identity
/// on every surface and the `<skill-path>` of its `skill://` URIs.
///
/// The FINAL segment is the skill's name and follows the Agent Skills
/// naming rule (1-64 of `[a-z0-9-]`, no leading, trailing or doubled
/// hyphen), because SEP-2640 makes the URI's last segment equal the
/// frontmatter `name`. Leading segments are an organizational prefix and
/// only need to be safe path segments.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SkillSlug(String);

impl SkillSlug {
    pub fn parse(raw: &str) -> Result<Self, SlugError> {
        if raw.is_empty() {
            return Err(SlugError::Empty);
        }
        if raw.contains('\\') {
            return Err(SlugError::Separator);
        }
        let mut segments: Vec<&str> = raw.split('/').collect();
        let name = segments.pop().expect("split yields at least one segment");
        for segment in segments {
            if segment.is_empty() || segment.starts_with('.') {
                return Err(SlugError::BadSegment(segment.to_owned()));
            }
            // Lowercase only: the first segment is a URI authority, which
            // RFC 3986 compares case-insensitively, so `Acme/x` and
            // `acme/x` could collapse into one skill in a normalizing
            // client.
            if let Some(c) = segment
                .chars()
                .find(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.')))
            {
                return Err(SlugError::BadChar(c));
            }
        }
        if name.is_empty() || name.len() > 64 {
            return Err(SlugError::NameLength);
        }
        if let Some(c) = name
            .chars()
            .find(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-'))
        {
            return Err(SlugError::BadChar(c));
        }
        if name.starts_with('-') || name.ends_with('-') || name.contains("--") {
            return Err(SlugError::BadHyphen);
        }
        Ok(Self(raw.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The final segment — what the frontmatter `name` must equal.
    #[must_use]
    pub fn name(&self) -> &str {
        self.0.rsplit('/').next().expect("rsplit yields at least one segment")
    }
}

impl AsRef<str> for SkillSlug {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SkillSlug {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl Serialize for SkillSlug {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(s)
    }
}

impl<'de> Deserialize<'de> for SkillSlug {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let raw = String::deserialize(d)?;
        Self::parse(&raw).map_err(|e| D::Error::custom(format!("invalid skill slug '{raw}': {e}")))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SlugError {
    #[error("slug is empty")]
    Empty,
    #[error("slug cannot contain '\\'")]
    Separator,
    #[error("path segment '{0}' is empty or hidden")]
    BadSegment(String),
    #[error("skill name must be 1-64 characters")]
    NameLength,
    #[error("slug contains invalid character '{0}' — a skill name is [a-z0-9-]")]
    BadChar(char),
    #[error("skill name cannot start or end with '-' or contain '--'")]
    BadHyphen,
}

/// Whether one skill nests inside the other, by slug or by directory.
fn overlaps((a_slug, a_dir): (&SkillSlug, &Path), (b_slug, b_dir): (&SkillSlug, &Path)) -> bool {
    let nested_slug = |outer: &str, inner: &str| inner.strip_prefix(outer).is_some_and(|rest| rest.starts_with('/'));

    nested_slug(a_slug.as_str(), b_slug.as_str())
        || nested_slug(b_slug.as_str(), a_slug.as_str())
        || a_dir.starts_with(b_dir)
        || b_dir.starts_with(a_dir)
}

/// One loaded skill. Carries the full body + frontmatter so the MCP
/// `read_skill` tool can render everything.
#[derive(Debug, Clone, Serialize)]
pub struct Skill {
    pub slug: SkillSlug,
    pub title: String,
    pub description: String,
    pub body: String,
    pub path: PathBuf,
    /// Raw YAML frontmatter; `yaml_serde::Value` to stay agnostic of
    /// the author's schema.
    pub frontmatter: YamlValue,
}

/// Owned skill catalogue. Carries its configured roots `dirs` so
/// call sites never re-pass them. `reload` rescans every root.
/// First-root-wins on slug collision (warn names both paths); missing
/// roots warn + skip (no auto-mkdir, no canonicalize).
pub struct SkillsRegistry {
    entries: Vec<crate::config::ResolvedSkillEntry>,
    skills: RwLock<HashMap<SkillSlug, Skill>>,
    order: RwLock<Vec<SkillSlug>>,
}

impl SkillsRegistry {
    /// Build a registry scanning every root in `entries`. Does *not*
    /// call `reload` — callers trigger the initial load explicitly so
    /// load-time failures surface in the logs next to the other init
    /// steps. Roots are stored as-is; `reload` skips
    /// missing ones with a warning. Per-entry `ignore` glob (when
    /// present) drops slugs matching any pattern post-load.
    #[must_use]
    pub fn new(entries: Vec<crate::config::ResolvedSkillEntry>) -> Self {
        Self {
            entries,
            skills: RwLock::new(HashMap::new()),
            order: RwLock::new(Vec::new()),
        }
    }

    /// Rescan the on-disk layout; replace the in-memory table on
    /// success. Roots are processed in iteration order — earlier
    /// roots win on slug collision, and on overlap.
    ///
    /// Two skills OVERLAP when one's slug or directory nests inside the
    /// other's. Within one root that is an ordinary nested skill. Across
    /// roots it is not: the outer skill serves the inner one's files
    /// under its own URIs, so the same `skill://` path would name two
    /// different files, or one file would be two skills a host cannot
    /// relate.
    pub fn reload(&self) -> Result<()> {
        let mut order = Vec::new();
        let mut map: HashMap<SkillSlug, Skill> = HashMap::new();
        // Root index and canonical directory per kept skill — canonical,
        // so a root reached through a symlink still overlaps the tree it
        // points into.
        let mut kept: HashMap<SkillSlug, (usize, PathBuf)> = HashMap::new();
        for (root, entry) in self.entries.iter().enumerate() {
            if !entry.dir.exists() {
                warn!(dir = %entry.dir.display(), "skills root does not exist — skipping");
                continue;
            }
            let loaded = loader::load_skills(&entry.dir)?;
            for skill in loaded {
                // debug, not warn: an allow-list naming three slugs
                // excludes every other one, and a warning per exclusion
                // would bury the log it shares with the ignore path.
                if let Some(glob) = &entry.include {
                    if !glob.is_match(skill.slug.as_str()) {
                        debug!(
                            slug = %skill.slug,
                            dir = %entry.dir.display(),
                            "skills registry: slug outside include glob — skipping",
                        );
                        continue;
                    }
                }
                if let Some(glob) = &entry.ignore {
                    if glob.is_match(skill.slug.as_str()) {
                        warn!(
                            slug = %skill.slug,
                            dir = %entry.dir.display(),
                            "skills registry: slug matches ignore glob — skipping",
                        );
                        continue;
                    }
                }
                if let Some(prev) = map.get(&skill.slug) {
                    warn!(
                        slug = %skill.slug,
                        kept = %prev.path.display(),
                        skipped = %skill.path.display(),
                        "skills registry: slug collision — first root wins",
                    );
                    continue;
                }
                let dir = skill
                    .path
                    .parent()
                    .and_then(|dir| std::fs::canonicalize(dir).ok())
                    .unwrap_or_else(|| skill.path.clone());
                if let Some(prev) = map.values().find(|prev| {
                    let (prev_root, prev_dir) = &kept[&prev.slug];
                    *prev_root != root && overlaps((&prev.slug, prev_dir), (&skill.slug, &dir))
                }) {
                    warn!(
                        slug = %skill.slug,
                        kept = %prev.path.display(),
                        skipped = %skill.path.display(),
                        "skills registry: skill nests with one from another root — first root wins",
                    );
                    continue;
                }
                kept.insert(skill.slug.clone(), (root, dir));
                order.push(skill.slug.clone());
                map.insert(skill.slug.clone(), skill);
            }
        }
        let count = map.len();
        {
            let mut skills = self.skills.write().expect("skills lock poisoned");
            let mut ord = self.order.write().expect("order lock poisoned");
            *skills = map;
            *ord = order;
        }
        let dirs_display: Vec<String> = self.entries.iter().map(|e| e.dir.display().to_string()).collect();
        // `debug`, not `info`: the launcher's canonical "skills
        // registry built" info line lives in `resolve::build_skills_registry_with`
        // with stable field names; this per-reload detail would
        // duplicate it in the launch narrative.
        debug!(count, dirs = ?dirs_display, "skills registry: reloaded");
        Ok(())
    }

    /// The configured directory entries this registry scans. Consumed
    /// by the auto-inject builder to forward `--skill-dir` /
    /// `--skill-dir` CLI args to the sidecar without re-deriving
    /// them from the loaded skills list.
    #[must_use]
    pub fn dirs(&self) -> &[crate::config::ResolvedSkillEntry] {
        &self.entries
    }

    /// Snapshot of every loaded skill, sorted by slug. Clones are
    /// cheap — skill bodies are behind `Arc` / owned strings and the
    /// caller usually pulls one or two per call.
    #[must_use]
    pub fn list(&self) -> Vec<Skill> {
        let skills = self.skills.read().expect("skills lock poisoned");
        let order = self.order.read().expect("order lock poisoned");
        order.iter().filter_map(|slug| skills.get(slug).cloned()).collect()
    }

    /// Lookup by slug. Returns an owned clone so the caller doesn't
    /// hold the read lock across their work. Test-only — the MCP
    /// server reads through `list()`.
    #[cfg(test)]
    #[must_use]
    pub fn get(&self, slug: &SkillSlug) -> Option<Skill> {
        let skills = self.skills.read().expect("skills lock poisoned");
        skills.get(slug).cloned()
    }

    #[cfg(test)]
    #[must_use]
    pub fn count(&self) -> usize {
        self.skills.read().expect("skills lock poisoned").len()
    }
}

impl std::fmt::Debug for SkillsRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let dirs: Vec<&PathBuf> = self.entries.iter().map(|e| &e.dir).collect();
        f.debug_struct("SkillsRegistry").field("dirs", &dirs).finish()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use tempfile::TempDir;

    use super::*;

    fn seed_skill(dir: &Path, slug: &str, desc: &str, body: &str) {
        let skill_dir = dir.join(slug);
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: {slug}\ndescription: {desc}\n---\n\n# {slug}\n\n{body}\n"),
        )
        .unwrap();
    }

    fn entry(dir: PathBuf) -> crate::config::ResolvedSkillEntry {
        crate::config::ResolvedSkillEntry {
            dir,
            ignore_patterns: vec![],
            ignore: None,
            include_patterns: vec![],
            include: None,
            watch: true,
        }
    }

    fn entry_with_ignore(dir: PathBuf, patterns: &[&str]) -> crate::config::ResolvedSkillEntry {
        let mut builder = globset::GlobSetBuilder::new();
        for p in patterns {
            builder.add(globset::Glob::new(p).expect("test glob compiles"));
        }
        crate::config::ResolvedSkillEntry {
            dir,
            ignore_patterns: patterns.iter().map(|s| s.to_string()).collect(),
            ignore: Some(builder.build().expect("test glob set builds")),
            include_patterns: vec![],
            include: None,
            watch: true,
        }
    }

    fn entry_with_include(dir: PathBuf, patterns: &[&str]) -> crate::config::ResolvedSkillEntry {
        let mut builder = globset::GlobSetBuilder::new();
        for p in patterns {
            builder.add(globset::Glob::new(p).expect("test glob compiles"));
        }
        crate::config::ResolvedSkillEntry {
            dir,
            ignore_patterns: vec![],
            ignore: None,
            include_patterns: patterns.iter().map(|s| s.to_string()).collect(),
            include: Some(builder.build().expect("test glob set builds")),
            watch: true,
        }
    }

    fn build_registry(tmp: &TempDir) -> SkillsRegistry {
        SkillsRegistry::new(vec![entry(tmp.path().to_path_buf())])
    }

    #[test]
    fn slug_parse_rejects_bad_shapes() {
        assert!(SkillSlug::parse("").is_err());
        assert!(SkillSlug::parse(".").is_err());
        assert!(SkillSlug::parse("..").is_err());
        assert!(SkillSlug::parse("../escape").is_err());
        assert!(SkillSlug::parse(".hidden/skill").is_err());
        assert!(SkillSlug::parse("a//b").is_err());
        assert!(SkillSlug::parse("Foo").is_err());
        assert!(SkillSlug::parse("-leading").is_err());
        assert!(SkillSlug::parse("trailing-").is_err());
        assert!(SkillSlug::parse("double--hyphen").is_err());
        assert!(SkillSlug::parse("under_score").is_err());
        assert!(SkillSlug::parse("has space").is_err());
        assert!(SkillSlug::parse(&"x".repeat(65)).is_err());
        assert!(SkillSlug::parse("ok").is_ok());
        assert!(SkillSlug::parse("1leading-digit").is_ok());
    }

    /// Only the final segment is a skill NAME; the rest is an
    /// organizational prefix the spec leaves to the server.
    #[test]
    fn a_nested_slug_names_its_final_segment() {
        let slug = SkillSlug::parse("acme/billing_v2/refunds").unwrap();
        assert_eq!(slug.name(), "refunds");
        assert!(
            SkillSlug::parse("Acme/refunds").is_err(),
            "an authority is case-insensitive"
        );
        assert_eq!(SkillSlug::parse("git-commit").unwrap().name(), "git-commit");
    }

    #[test]
    fn reload_fills_registry_in_dir_order() {
        let tmp = TempDir::new().unwrap();
        seed_skill(tmp.path(), "a", "alpha", "alpha body");
        seed_skill(tmp.path(), "b", "beta", "beta body");
        let reg = build_registry(&tmp);
        reg.reload().unwrap();
        assert_eq!(reg.count(), 2);

        let list = reg.list();
        let ids: Vec<&str> = list.iter().map(|s| s.slug.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
    }

    #[test]
    fn get_returns_some_for_known_and_none_for_unknown() {
        let tmp = TempDir::new().unwrap();
        seed_skill(tmp.path(), "known", "k", "k body");
        let reg = build_registry(&tmp);
        reg.reload().unwrap();
        let ok = SkillSlug::parse("known").unwrap();
        let miss = SkillSlug::parse("missing").unwrap();
        assert!(reg.get(&ok).is_some());
        assert!(reg.get(&miss).is_none());
    }

    #[test]
    fn multi_root_loads_skills_from_every_existing_dir() {
        let a = TempDir::new().unwrap();
        let b = TempDir::new().unwrap();
        seed_skill(a.path(), "a-skill", "from a", "a body");
        seed_skill(b.path(), "b-skill", "from b", "b body");
        let reg = SkillsRegistry::new(vec![entry(a.path().to_path_buf()), entry(b.path().to_path_buf())]);
        reg.reload().unwrap();
        assert_eq!(reg.count(), 2);
        assert!(reg.get(&SkillSlug::parse("a-skill").unwrap()).is_some());
        assert!(reg.get(&SkillSlug::parse("b-skill").unwrap()).is_some());
    }

    #[test]
    fn multi_root_first_wins_on_slug_collision() {
        let a = TempDir::new().unwrap();
        let b = TempDir::new().unwrap();
        seed_skill(a.path(), "shared", "from a", "FROM_A");
        seed_skill(b.path(), "shared", "from b", "FROM_B");
        let reg = SkillsRegistry::new(vec![entry(a.path().to_path_buf()), entry(b.path().to_path_buf())]);
        reg.reload().unwrap();
        assert_eq!(reg.count(), 1);
        let kept = reg.get(&SkillSlug::parse("shared").unwrap()).unwrap();
        assert!(kept.body.contains("FROM_A"));
        assert!(kept.path.starts_with(a.path()));
    }

    /// Overlays make overlapping roots ordinary. A skill nesting with
    /// one from an EARLIER root would put two files behind one URI, or
    /// serve one file as two unrelated skills, so it is refused.
    #[test]
    fn a_skill_nesting_with_one_from_another_root_is_refused() {
        fn write(dir: &Path, name: &str) {
            fs::create_dir_all(dir).unwrap();
            fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: d\n---\n\nbody\n"),
            )
            .unwrap();
        }
        let slugs = |reg: &SkillsRegistry| -> Vec<String> { reg.list().iter().map(|s| s.slug.to_string()).collect() };

        // The same tree reached from roots `a` and `a/b`.
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a");
        write(&a.join("b"), "b");
        write(&a.join("b/x"), "x");
        let reg = SkillsRegistry::new(vec![entry(a.clone()), entry(a.join("b"))]);
        reg.reload().unwrap();
        assert_eq!(slugs(&reg), ["b", "b/x"], "within one root, nesting stays legal");

        // The same, with the second root reached through a symlink.
        #[cfg(unix)]
        {
            let link = tmp.path().join("link");
            std::os::unix::fs::symlink(a.join("b"), &link).unwrap();
            let alone = SkillsRegistry::new(vec![entry(link.clone())]);
            alone.reload().unwrap();
            assert_eq!(slugs(&alone), ["x"], "the linked root is walked");
            let reg = SkillsRegistry::new(vec![entry(a.clone()), entry(link)]);
            reg.reload().unwrap();
            assert_eq!(slugs(&reg), ["b", "b/x"], "a symlinked root still overlaps");
        }

        // Disjoint directories whose slugs nest: `team` would serve
        // `team/review/SKILL.md` from a different file than `team/review`.
        let first = TempDir::new().unwrap();
        let second = TempDir::new().unwrap();
        write(&first.path().join("team"), "team");
        write(&second.path().join("team/review"), "review");
        let reg = SkillsRegistry::new(vec![
            entry(first.path().to_path_buf()),
            entry(second.path().to_path_buf()),
        ]);
        reg.reload().unwrap();
        assert_eq!(slugs(&reg), ["team"]);
    }

    #[test]
    fn missing_root_warns_and_skips_without_panic() {
        let a = TempDir::new().unwrap();
        seed_skill(a.path(), "alpha", "alpha", "alpha body");
        let missing = std::path::PathBuf::from("/nonexistent-skills-root-xyz-k268");
        let reg = SkillsRegistry::new(vec![entry(missing), entry(a.path().to_path_buf())]);
        reg.reload().unwrap();
        assert_eq!(reg.count(), 1);
        assert!(reg.get(&SkillSlug::parse("alpha").unwrap()).is_some());
    }

    #[test]
    fn include_glob_keeps_only_matching_slugs() {
        let tmp = TempDir::new().unwrap();
        seed_skill(tmp.path(), "gitlab-mr-create", "gitlab", "body");
        seed_skill(tmp.path(), "git-commit", "git", "body");
        seed_skill(tmp.path(), "linear-triage", "linear", "body");
        let reg = SkillsRegistry::new(vec![entry_with_include(
            tmp.path().to_path_buf(),
            &["gitlab-*", "git-commit"],
        )]);
        reg.reload().unwrap();
        assert_eq!(reg.count(), 2);
        assert!(reg.get(&SkillSlug::parse("gitlab-mr-create").unwrap()).is_some());
        assert!(reg.get(&SkillSlug::parse("git-commit").unwrap()).is_some());
        assert!(reg.get(&SkillSlug::parse("linear-triage").unwrap()).is_none());
    }

    /// Deny beats allow, the same way it does for `[[mcps]]`.
    #[test]
    fn skill_ignore_beats_include_on_overlap() {
        let tmp = TempDir::new().unwrap();
        seed_skill(tmp.path(), "gitlab-mr-create", "gitlab", "body");
        seed_skill(tmp.path(), "gitlab-mr-review", "gitlab", "body");
        let mut include = globset::GlobSetBuilder::new();
        include.add(globset::Glob::new("gitlab-*").unwrap());
        let mut ignore = globset::GlobSetBuilder::new();
        ignore.add(globset::Glob::new("*-review").unwrap());
        let entry = crate::config::ResolvedSkillEntry {
            dir: tmp.path().to_path_buf(),
            ignore_patterns: vec!["*-review".into()],
            ignore: Some(ignore.build().unwrap()),
            include_patterns: vec!["gitlab-*".into()],
            include: Some(include.build().unwrap()),
            watch: true,
        };
        let reg = SkillsRegistry::new(vec![entry]);
        reg.reload().unwrap();
        assert_eq!(reg.count(), 1);
        assert!(reg.get(&SkillSlug::parse("gitlab-mr-create").unwrap()).is_some());
    }

    #[test]
    fn ignore_glob_drops_matching_slugs() {
        let tmp = TempDir::new().unwrap();
        seed_skill(tmp.path(), "git-commit", "git", "body");
        seed_skill(tmp.path(), "work-internal", "work", "body");
        seed_skill(tmp.path(), "work-experimental", "work", "body");
        let reg = SkillsRegistry::new(vec![entry_with_ignore(tmp.path().to_path_buf(), &["work-*"])]);
        reg.reload().unwrap();
        assert_eq!(reg.count(), 1);
        assert!(reg.get(&SkillSlug::parse("git-commit").unwrap()).is_some());
        assert!(reg.get(&SkillSlug::parse("work-internal").unwrap()).is_none());
    }
}
