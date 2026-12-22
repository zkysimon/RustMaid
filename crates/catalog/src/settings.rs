use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use reqwest::Url;
use serde::Deserialize;
use serde_json::Value;

use crate::{feed::parse_directory, CatalogSource, Dialect, MODIFY_SOURCE, PYRO_SOURCE};

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct Settings {
    git_source: Option<String>,
    git_ssh: Option<String>,
    plugin_sources: Option<BTreeMap<String, Value>>,
    plugin_dialects: Option<BTreeMap<String, Value>>,
    // Extra feeds explicitly approved by the owner. Worker-managed indexes do not grant trust.
    plugin_catalog_remotes: Vec<(Value, String)>,
}

impl Settings {
    pub fn overrides(&self) -> BTreeMap<String, Dialect> {
        self.plugin_dialects
            .iter()
            .flatten()
            .filter_map(|(name, value)| Some((name.clone(), Dialect::from_name(value.as_str()?)?)))
            .collect()
    }

    // Keep invalid native settings local to native operations. In particular an unsafe
    // native URL must neither disable the historical feeds nor trigger a default source.
    pub fn native_sources(&self) -> Vec<Result<Url>> {
        let primary = self.plugin_sources.as_ref().and_then(|s| s.get("native"));
        let extra = self
            .plugin_catalog_remotes
            .iter()
            .filter(|(_, kind)| kind == "native")
            .map(|(url, _)| url);
        let mut seen = BTreeSet::new();
        primary
            .into_iter()
            .chain(extra)
            .map(|v| {
                parse_directory(
                    v.as_str()
                        .context("native catalog source must be a URL string")?,
                )
            })
            .filter(|result| match result {
                Ok(url) => seen.insert(url.clone()),
                Err(_) => true,
            })
            .collect()
    }

    pub fn sources(&self) -> Result<Vec<CatalogSource>> {
        let mirror = |dialect: Dialect| match self
            .plugin_sources
            .as_ref()
            .and_then(|sources| sources.get(dialect.as_str()))
            .and_then(Value::as_str)
        {
            Some(url) if !url.is_empty() => url,
            _ if dialect == Dialect::Modify => MODIFY_SOURCE,
            _ => PYRO_SOURCE,
        };
        let configured = self.git_source.as_deref().unwrap_or(PYRO_SOURCE);
        let mut primary = configured.to_owned();
        let mut migrated = None;
        let repo = self
            .git_ssh
            .as_deref()
            .unwrap_or("")
            .trim_end_matches('/')
            .trim_end_matches(".git")
            .to_ascii_lowercase();
        let rewritten = configured.replace(
            "TeamPGM/PagerMaid_Plugins/",
            "TeamPGM/PagerMaid_Plugins_Pyro/",
        );
        if rewritten != primary {
            if repo.ends_with("/pagermaid-pyro") {
                migrated = Some(std::mem::replace(&mut primary, rewritten));
            } else if !repo.ends_with("/pagermaid-modify") {
                migrated = Some(rewritten);
            }
        }
        let default = if repo.ends_with("/pagermaid-modify") {
            Dialect::Modify
        } else {
            Dialect::Pyro
        };
        let slots = [
            (Dialect::Pyro, PYRO_SOURCE),
            (Dialect::Modify, MODIFY_SOURCE),
        ];
        for (dialect, official) in slots {
            if primary.trim_end_matches('/') == official.trim_end_matches('/') {
                primary = mirror(dialect).to_owned();
                break;
            }
        }
        let primary_dialect = slots
            .iter()
            .find(|(dialect, _)| {
                mirror(*dialect).trim_end_matches('/') == primary.trim_end_matches('/')
            })
            .map(|(dialect, _)| *dialect)
            .or_else(|| known_dialect(&primary))
            .unwrap_or(default);
        let mut sources = vec![CatalogSource::new(primary_dialect, &primary)?];
        if let Some(url) = migrated {
            sources.push(CatalogSource::new(
                known_dialect(&url).unwrap_or(primary_dialect),
                &url,
            )?);
        }
        for (dialect, _) in slots {
            let candidate = CatalogSource::new(dialect, mirror(dialect))?;
            if !sources.iter().any(|s| s.url() == candidate.url()) {
                sources.push(candidate);
            }
        }
        for (url, kind) in &self.plugin_catalog_remotes {
            if kind == "native" {
                continue;
            }
            let dialect = Dialect::from_name(kind)
                .with_context(|| format!("unknown catalog dialect {kind:?}"))?;
            let candidate =
                CatalogSource::new(dialect, url.as_str().context("expected catalog URL")?)?;
            if !sources.iter().any(|s| s.url() == candidate.url()) {
                sources.push(candidate);
            }
        }
        Ok(sources)
    }
}

pub(crate) fn known_dialect(value: &str) -> Option<Dialect> {
    let url = Url::parse(value).ok()?;
    match url.host_str()? {
        "v1.xtaolabs.com" => return Some(Dialect::Modify),
        "v2.xtaolabs.com" => return Some(Dialect::Pyro),
        _ => (),
    }
    let path = url.path().to_ascii_lowercase();
    let has = |segment| path.split('/').any(|p| p == segment);
    if has("pagermaid_plugins_pyro") || (has("pagermaid_plugins") && has("v2")) {
        Some(Dialect::Pyro)
    } else if has("pagermaid_plugins") {
        Some(Dialect::Modify)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_sources_require_explicit_configuration_and_deduplicate_normalized_urls() {
        assert!(Settings::default().native_sources().is_empty());
        let settings: Settings = serde_yaml_ng::from_str(
            "plugin_sources: {native: 'HTTPS://REPO.EXAMPLE:443/plugins///'}\nplugin_catalog_remotes: [['https://repo.example/plugins', native]]",
        ).unwrap();
        let native = settings
            .native_sources()
            .into_iter()
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            native.iter().map(Url::as_str).collect::<Vec<_>>(),
            ["https://repo.example/plugins/"]
        );
        assert_eq!(
            settings.sources().unwrap(),
            Settings::default().sources().unwrap()
        );
    }

    #[test]
    fn both_official_sources_and_legacy_raw_migration_have_stable_dialects() {
        let official = Settings::default().sources().unwrap();
        assert_eq!(
            official.iter().map(CatalogSource::url).collect::<Vec<_>>(),
            [PYRO_SOURCE, MODIFY_SOURCE]
        );
        let settings: Settings = serde_yaml_ng::from_str(
            "git_source: https://mirror.example/TeamPGM/PagerMaid_Plugins/branch/\ngit_ssh: https://github.com/TeamPGM/PagerMaid-Pyro.git\nplugin_dialects: {a: modify, unknown: future}\n",
        ).unwrap();
        let sources = settings.sources().unwrap();
        assert_eq!(sources[0].dialect, Dialect::Pyro);
        assert!(sources[0].url().ends_with("PagerMaid_Plugins_Pyro/branch/"));
        assert_eq!(sources[1].dialect, Dialect::Modify);
        assert_eq!(&sources[2..], &official);
        assert_eq!(
            settings.overrides(),
            BTreeMap::from([("a".to_owned(), Dialect::Modify)])
        );
    }
}
