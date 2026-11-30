//! Profile templates — one `[[profiles]]` entry expanded into a profile
//! per model (and per effort level) its vendor reports.
//!
//! A template is an ordinary profile with `template.enabled = true` and
//! `{model}` (optionally `{effort}`) in its id. Expansion runs after every
//! config layer folds and before validation, so the launch, `profiles`,
//! completion and the harness all see the same generated profiles.
//!
//! Listing a vendor's models runs that vendor (or reads its files), so it
//! is cached under `paths::cache_dir()` and refreshed only when the
//! [`SyncPolicy`] allows: a launch refreshes an empty or stale cache,
//! `profiles --sync` forces it, and completion and the MCP sidecars never
//! list — they expand from whatever the cache holds.

mod cache;
mod upstream;

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};

use crate::config::{Config, ProfileConfig, ProfileTemplate, RenameKind};
use crate::resolve::profile::ResolvedProfile;

pub(crate) use upstream::UpstreamModel;

const MODEL: &str = "{model}";
const NAME: &str = "{name}";
const FAMILY: &str = "{family}";
const EFFORT: &str = "{effort}";
/// What `{effort}` renders as for a model that reports no effort levels.
const NO_EFFORT: &str = "default";
/// A failed listing is retried after this long rather than on every launch.
const FAILURE_RETRY: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SyncPolicy {
    /// Refresh an empty, stale or failed-long-ago cache; a listing
    /// failure warns and keeps the previous models.
    Auto,
    /// Refresh every template; any failure fails the command.
    Force,
    /// Never list; expand from the cache only, and skip a template that
    /// cannot be prepared instead of failing — completers and sidecars
    /// must not die over a template.
    Never,
}

/// What expansion left behind for the caller's error reporting.
#[derive(Debug, Default)]
pub(crate) struct Expanded {
    /// Enabled templates that produced no profile, because their cache
    /// is empty or every model was filtered out.
    pub unsynced: Vec<String>,
}

impl Expanded {
    /// `Config::validate`, naming unsynced templates when it fails — an
    /// empty profile list or a default pointing at a generated id is
    /// otherwise reported as a config mistake.
    pub(crate) fn validate(&self, cfg: &Config) -> Result<()> {
        let result = cfg.validate();
        if self.unsynced.is_empty() {
            return result;
        }

        result.with_context(|| {
            format!(
                "template(s) {} expanded to no profile: run `hyprpilot profiles --sync`",
                self.unsynced.join(", ")
            )
        })
    }
}

/// Replace every template entry in `cfg.profiles` with the profiles it
/// expands to, in place. Explicit profiles win over generated ones with
/// the same id; between two templates, the first one wins.
pub(crate) fn expand(cfg: &mut Config, policy: SyncPolicy) -> Result<Expanded> {
    if !cfg.profiles.iter().any(|profile| profile.template.is_some()) {
        return Ok(Expanded::default());
    }

    let refresh = Duration::from_secs(
        24 * 60
            * 60
            * cfg
                .profile
                .template_refresh_days
                .expect("profile.template_refresh_days seeded by defaults.toml"),
    );
    let mut seen: HashSet<String> = cfg
        .profiles
        .iter()
        .filter(|profile| profile.template.is_none())
        .map(|profile| profile.id.clone())
        .collect();
    let mut expanded = Expanded::default();
    let mut failures = Vec::new();
    let mut profiles = Vec::with_capacity(cfg.profiles.len());

    for entry in &cfg.profiles {
        if entry.template.is_none() {
            profiles.push(entry.clone());
            continue;
        }
        let generated = match expand_one(cfg, entry, policy, refresh) {
            Ok(Some(generated)) => generated,
            Ok(None) => continue,
            Err(err) if policy == SyncPolicy::Never => {
                tracing::warn!(template = %entry.id, "templates: skipping template: {err:#}");
                continue;
            }
            Err(err) if policy == SyncPolicy::Force => {
                failures.push(format!("{}: {err:#}", entry.id));
                continue;
            }
            Err(err) => return Err(err.context(format!("template {}", entry.id))),
        };
        if generated.is_empty() {
            if policy != SyncPolicy::Never {
                tracing::warn!(template = %entry.id, "templates: no listed model matched; the template expands to nothing");
            }
            expanded.unsynced.push(entry.id.clone());
        }
        for profile in generated {
            if seen.insert(profile.id.clone()) {
                profiles.push(profile);
            } else {
                tracing::warn!(template = %entry.id, id = %profile.id, "templates: id already taken; skipping");
            }
        }
    }

    if !failures.is_empty() {
        bail!("template sync failed:\n{}", failures.join("\n"));
    }
    cfg.profiles = profiles;

    Ok(expanded)
}

/// `None` when the patched template is switched off.
fn expand_one(
    cfg: &Config,
    entry: &ProfileConfig,
    policy: SyncPolicy,
    refresh: Duration,
) -> Result<Option<Vec<ProfileConfig>>> {
    // Patched, so a `$match` patch can switch the template off and supply
    // the account env the listing runs under.
    let patched = crate::resolve::resolve_effective_profile(cfg, Some(&entry.id), &[])?;
    let template = patched
        .template
        .as_ref()
        .expect("a template entry keeps its block through patching");
    if !template.enabled {
        return Ok(None);
    }
    if ![MODEL, NAME, FAMILY]
        .iter()
        .any(|placeholder| entry.id.contains(placeholder))
    {
        bail!("a template id must contain `{MODEL}`, `{NAME}` or `{FAMILY}`");
    }
    let filter = ModelFilter::new(template)?;

    let resolved = ResolvedProfile::from_profile_explicit(&patched, cfg)?;
    let key = cache::key(&resolved);
    let cached = cache::read(&key);
    let models = if needs_sync(policy, cached.as_ref(), jiff::Timestamp::now(), refresh) {
        sync(&resolved, &key, cached, policy)?
    } else {
        let cached = cached.unwrap_or_else(|| cache::Entry::listed(Vec::new()));
        if let (Some(err), SyncPolicy::Auto) = (&cached.error, policy) {
            tracing::warn!(template = %entry.id, "templates: the last model listing failed, retrying within the hour: {err}");
        }
        cached.models
    };

    // Rendered from the UNPATCHED entry: patches fold onto each generated
    // id at resolve time, and folding them here too would apply them twice.
    Ok(Some(render(entry, &filter, &models)))
}

fn sync(
    resolved: &ResolvedProfile,
    key: &str,
    cached: Option<cache::Entry>,
    policy: SyncPolicy,
) -> Result<Vec<UpstreamModel>> {
    let previous = cached.map(|entry| entry.models).unwrap_or_default();
    match upstream::list(resolved) {
        Ok(models) => {
            cache::write(key, &cache::Entry::listed(models.clone()));
            Ok(models)
        }
        Err(err) => {
            cache::write(key, &cache::Entry::failed(previous.clone(), &err));
            if policy == SyncPolicy::Force {
                return Err(err);
            }
            tracing::warn!("templates: model listing failed, keeping the previous list: {err:#}");
            Ok(previous)
        }
    }
}

fn needs_sync(policy: SyncPolicy, cached: Option<&cache::Entry>, now: jiff::Timestamp, refresh: Duration) -> bool {
    match policy {
        SyncPolicy::Never => false,
        SyncPolicy::Force => true,
        SyncPolicy::Auto => {
            let Some(entry) = cached else { return true };
            let age = entry.age(now);
            if entry.error.is_some() {
                age >= FAILURE_RETRY
            } else {
                !refresh.is_zero() && age >= refresh
            }
        }
    }
}

struct ModelFilter {
    include: Option<GlobSet>,
    exclude: GlobSet,
    rename: Vec<(regex::Regex, String)>,
}

impl ModelFilter {
    fn new(template: &ProfileTemplate) -> Result<Self> {
        let set = |patterns: &[String]| -> Result<GlobSet> {
            let mut builder = GlobSetBuilder::new();
            for pattern in patterns {
                builder.add(Glob::new(pattern).map_err(|err| anyhow!("template glob `{pattern}`: {err}"))?);
            }
            builder.build().map_err(|err| anyhow!("template globs: {err}"))
        };

        Ok(Self {
            include: (!template.include.is_empty())
                .then(|| set(&template.include))
                .transpose()?,
            exclude: set(&template.exclude)?,
            rename: template
                .rename
                .iter()
                .map(|rule| match rule.kind {
                    RenameKind::Replace => regex::Regex::new(&rule.from)
                        .map(|from| (from, rule.to.clone()))
                        .map_err(|err| anyhow!("template rename `{}`: {err}", rule.from)),
                })
                .collect::<Result<_>>()?,
        })
    }

    fn rename(&self, id: String) -> String {
        self.rename
            .iter()
            .fold(id, |id, (from, to)| from.replace_all(&id, to.as_str()).into_owned())
    }

    fn allows(&self, model: &str) -> bool {
        !self.exclude.is_match(model) && self.include.as_ref().is_none_or(|include| include.is_match(model))
    }
}

fn render(entry: &ProfileConfig, filter: &ModelFilter, models: &[UpstreamModel]) -> Vec<ProfileConfig> {
    let per_effort = entry.id.contains(EFFORT);
    let mut generated = Vec::new();
    for model in models.iter().filter(|model| filter.allows(&model.id)) {
        let efforts: Vec<Option<&str>> = if per_effort && !model.efforts.is_empty() {
            model.efforts.iter().map(|effort| Some(effort.as_str())).collect()
        } else {
            vec![None]
        };
        for effort in efforts {
            let mut profile = entry.clone();
            profile.id = filter.rename(
                entry
                    .id
                    .replace(MODEL, &model.id)
                    .replace(NAME, model.name())
                    .replace(FAMILY, model.family())
                    .replace(EFFORT, effort.unwrap_or(NO_EFFORT)),
            );
            profile.model = Some(model.id.clone());
            if let Some(effort) = effort {
                profile.effort = Some(effort.to_string());
            }
            profile.template = None;
            generated.push(profile);
        }
    }

    generated
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template_entry(id: &str, include: &[&str], exclude: &[&str]) -> ProfileConfig {
        let mut profile: ProfileConfig = serde_json::from_value(serde_json::json!({
            "id": id,
            "agent": "claude-code",
            "mode": "auto",
            "effort": "low",
            "template": { "enabled": true, "include": include, "exclude": exclude },
        }))
        .unwrap();
        profile.env.insert("KEEP".into(), "1".into());

        profile
    }

    fn models() -> Vec<UpstreamModel> {
        vec![
            UpstreamModel {
                id: "claude-opus-5-5".into(),
                efforts: vec!["low".into(), "max".into()],
                family: None,
            },
            UpstreamModel {
                id: "claude-haiku-4-5".into(),
                efforts: vec![],
                family: None,
            },
        ]
    }

    fn render_ids(entry: &ProfileConfig) -> Vec<String> {
        let filter = ModelFilter::new(entry.template.as_ref().unwrap()).unwrap();
        render(entry, &filter, &models()).into_iter().map(|p| p.id).collect()
    }

    #[test]
    fn renders_one_profile_per_model_and_effort() {
        let entry = template_entry("claude/{model}-{effort}", &[], &[]);
        let filter = ModelFilter::new(entry.template.as_ref().unwrap()).unwrap();
        let generated = render(&entry, &filter, &models());

        let ids: Vec<&str> = generated.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "claude/claude-opus-5-5-low",
                "claude/claude-opus-5-5-max",
                "claude/claude-haiku-4-5-default"
            ]
        );
        assert_eq!(generated[1].model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(generated[1].effort.as_deref(), Some("max"));
        // No effort levels: the template's own effort stays.
        assert_eq!(generated[2].effort.as_deref(), Some("low"));
        assert!(generated
            .iter()
            .all(|p| p.template.is_none() && p.mode.as_deref() == Some("auto")));
        assert_eq!(generated[0].env["KEEP"], "1");
    }

    #[test]
    fn without_an_effort_placeholder_renders_one_profile_per_model() {
        assert_eq!(
            render_ids(&template_entry("claude/{model}", &[], &[])),
            ["claude/claude-opus-5-5", "claude/claude-haiku-4-5"]
        );
    }

    #[test]
    fn family_and_name_keep_alias_style_ids() {
        let model = UpstreamModel {
            id: "claude-opus-5-5".into(),
            efforts: vec![],
            family: Some("opus".into()),
        };
        let gateway = UpstreamModel {
            id: "kilic/kilic.dev/cheap".into(),
            efforts: vec![],
            family: None,
        };
        let entry = template_entry("claude/{family}", &[], &[]);
        let filter = ModelFilter::new(entry.template.as_ref().unwrap()).unwrap();
        let generated = render(&entry, &filter, &[model]);
        assert_eq!(generated[0].id, "claude/opus");
        assert_eq!(generated[0].model.as_deref(), Some("claude-opus-5-5"));

        let entry = template_entry("kilic/{name}", &[], &[]);
        let filter = ModelFilter::new(entry.template.as_ref().unwrap()).unwrap();
        assert_eq!(render(&entry, &filter, &[gateway])[0].id, "kilic/cheap");
    }

    #[test]
    fn rename_rules_rewrite_the_id_in_order_but_not_the_model() {
        let mut entry = template_entry("claude/{model}", &[], &[]);
        entry.template.as_mut().unwrap().rename = serde_json::from_value(serde_json::json!([
            { "type": "replace", "from": "^claude/claude-", "to": "claude/" },
            { "from": "-(\\d+)-(\\d+)$", "to": "-$1.$2" },
        ]))
        .unwrap();
        let filter = ModelFilter::new(entry.template.as_ref().unwrap()).unwrap();

        let generated = render(&entry, &filter, &models());

        assert_eq!(generated[0].id, "claude/opus-5.5");
        assert_eq!(generated[0].model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(generated[1].id, "claude/haiku-4.5");
    }

    #[test]
    fn an_invalid_rename_regex_is_an_error() {
        let mut entry = template_entry("c/{model}", &[], &[]);
        entry.template.as_mut().unwrap().rename =
            serde_json::from_value(serde_json::json!([{ "from": "(", "to": "" }])).unwrap();

        assert!(ModelFilter::new(entry.template.as_ref().unwrap()).is_err());
    }

    #[test]
    fn exclude_beats_include() {
        assert_eq!(
            render_ids(&template_entry("c/{model}", &["claude-*"], &["*-haiku-*"])),
            ["c/claude-opus-5-5"]
        );
    }

    #[test]
    fn auto_syncs_an_empty_stale_or_long_failed_cache() {
        let now = jiff::Timestamp::now();
        let week = Duration::from_secs(7 * 24 * 60 * 60);
        let at = |ago: Duration| now.checked_sub(ago).unwrap();
        let listed = |ago| cache::Entry::listed_at(at(ago), vec![]);
        let failed = |ago| cache::Entry::failed_at(at(ago), vec![], "boom");

        assert!(needs_sync(SyncPolicy::Auto, None, now, week));
        assert!(!needs_sync(
            SyncPolicy::Auto,
            Some(&listed(Duration::from_secs(60))),
            now,
            week
        ));
        assert!(needs_sync(SyncPolicy::Auto, Some(&listed(week)), now, week));
        assert!(!needs_sync(SyncPolicy::Auto, Some(&listed(week)), now, Duration::ZERO));
        assert!(!needs_sync(
            SyncPolicy::Auto,
            Some(&failed(Duration::from_secs(60))),
            now,
            week
        ));
        assert!(needs_sync(SyncPolicy::Auto, Some(&failed(FAILURE_RETRY)), now, week));
        assert!(needs_sync(SyncPolicy::Force, Some(&listed(Duration::ZERO)), now, week));
        assert!(!needs_sync(SyncPolicy::Never, None, now, week));
    }

    fn config_with(profiles: Vec<ProfileConfig>) -> Config {
        let mut cfg: Config = toml::from_str(crate::config::DEFAULTS).unwrap();
        cfg.profiles = profiles;
        cfg
    }

    #[test]
    fn a_disabled_template_drops_out_and_explicit_ids_win() {
        let mut disabled = template_entry("off/{model}", &[], &[]);
        disabled.template.as_mut().unwrap().enabled = false;
        let mut explicit = template_entry("keep", &[], &[]);
        explicit.template = None;
        let mut cfg = config_with(vec![disabled, explicit]);

        let expanded = expand(&mut cfg, SyncPolicy::Never).unwrap();

        let ids: Vec<&str> = cfg.profiles.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["keep"]);
        assert!(expanded.unsynced.is_empty());
    }

    #[test]
    fn never_skips_an_invalid_template_and_auto_reports_it() {
        let mut cfg = config_with(vec![template_entry("no-placeholder", &[], &[])]);
        assert!(expand(&mut cfg.clone(), SyncPolicy::Never).is_ok());

        let err = expand(&mut cfg, SyncPolicy::Auto).unwrap_err();
        assert!(format!("{err:#}").contains("must contain `{model}`"), "{err:#}");
    }
}
