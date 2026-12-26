//! The public catalog has a single namespace. Keep the chosen offer intact so
//! installation uses the same source and package identity as the read commands.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{bail, ensure, Context, Result};
use pagermaid_catalog::{Catalog, CatalogSource, Dialect, RemotePlugin};

use crate::{
    catalog_admin::Changes,
    local_apt,
    packages::{self, Package},
};

pub(crate) enum Offer {
    Python(RemotePlugin),
    Distribution(local_apt::Offer),
    Local(Package),
}

pub(crate) fn bare_name(selector: &str) -> &str {
    selector.split_once(':').map_or(selector, |(_, name)| name)
}

impl Offer {
    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Distribution(p) => &p.name,
            Self::Python(p) => bare_name(&p.qualified_name),
            Self::Local(p) => &p.name,
        }
    }

    pub(crate) fn version(&self) -> String {
        match self {
            Self::Distribution(p) => p.version.clone(),
            Self::Python(p) => p
                .version
                .map_or_else(|| "None".to_owned(), |v| format!("{v:?}")),
            Self::Local(_) => "None".to_owned(),
        }
    }

    pub(crate) fn description(&self) -> &str {
        match self {
            Self::Distribution(p) => &p.description,
            Self::Python(p) => &p.des_short,
            Self::Local(_) => "",
        }
    }

    pub(crate) fn source(&self, _catalog: &Catalog) -> &str {
        match self {
            Self::Distribution(p) => &p.source,
            Self::Local(_) => "Local",
            Self::Python(p) => &p.remote_source,
        }
    }

    pub(super) async fn stage(
        self,
        root: &Path,
        catalog: &Catalog,
        update: bool,
        changes: &mut Changes,
    ) -> Result<bool> {
        let name = self.name().to_owned();
        let changed = match self {
            Self::Distribution(p) => {
                // Keep publication synchronous with taking the undo token. Dropping
                // the requesting future must not detach a pending disk mutation.
                let applied = local_apt::stage(root, &p, update)?;
                let changed = applied.changed();
                changes.push_local_for(applied, name.clone());
                changed
            }
            Self::Python(p) => {
                let applied = if update || p.installed {
                    // Older catalog versions may be current but edited locally.
                    // Verify the installed file and its source even on that no-op path.
                    catalog.installed_file(bare_name(&p.qualified_name)).await?;
                    catalog.update_reversible(&p.qualified_name).await?
                } else {
                    catalog.install_reversible(&p.qualified_name).await?
                };
                let changed = applied.changed();
                changes.push(applied);
                changed
            }
            Self::Local(p) => bail!("no configured source for {:?}", p.name),
        };
        Ok(changed)
    }
}

fn inventory(root: &Path) -> Result<BTreeMap<String, Package>> {
    let mut local = BTreeMap::new();
    for package in packages::discover(&root.join("plugins"))? {
        local.entry(package.name.clone()).or_insert(package);
    }
    Ok(local)
}

// Read commands can still display packages from reachable sources. Mutation
// always resolves one specific offer and propagates errors from that source.
fn reachable<T>(result: Result<Vec<T>>, failure: &mut Option<anyhow::Error>) -> Vec<T> {
    match result {
        Ok(rows) => rows,
        Err(error) => {
            failure.get_or_insert(error);
            Vec::new()
        }
    }
}

pub(crate) async fn list(
    root: &Path,
    catalog: &Catalog,
    pattern: Option<&str>,
) -> Result<Vec<Offer>> {
    let regex = pattern
        .map(|s| regex::RegexBuilder::new(s).case_insensitive(true).build())
        .transpose()
        .context("invalid plugin search pattern")?;
    let directory = root.to_owned();
    let distributions = tokio::task::spawn_blocking(move || local_apt::offers(&directory));
    let (python, distributions) = tokio::join!(catalog.list(), distributions);
    let mut failure = None;
    let mut rows = BTreeMap::new();
    for p in reachable(python, &mut failure) {
        let name = bare_name(&p.qualified_name).to_owned();
        // The catalog marks only the entry selected by its installed origin.
        if p.installed {
            rows.insert(name, Offer::Python(p));
        } else {
            rows.entry(name).or_insert(Offer::Python(p));
        }
    }
    let local = inventory(root)?;
    let historical = pagermaid_catalog::local_versions(root)?;
    for p in reachable(distributions?, &mut failure) {
        if !historical.contains_key(&p.name) {
            rows.insert(p.name.clone(), Offer::Distribution(p));
        }
    }
    for (name, package) in local {
        let matches = match rows.get(&name) {
            Some(Offer::Distribution(_)) => true,
            Some(Offer::Python(offer)) => offer.installed && historical.contains_key(&name),
            _ => false,
        };
        if !matches {
            rows.insert(name, Offer::Local(package));
        }
    }
    if rows.is_empty() {
        if let Some(error) = failure {
            return Err(error);
        }
    }
    Ok(rows
        .into_values()
        .filter(|p| regex.as_ref().is_none_or(|r| r.is_match(p.name())))
        .collect())
}

pub(crate) async fn lookup(
    root: &Path,
    catalog: &Catalog,
    selector: &str,
) -> Result<Option<Offer>> {
    resolve(root, catalog, selector, false).await
}

async fn resolve(
    root: &Path,
    catalog: &Catalog,
    selector: &str,
    update: bool,
) -> Result<Option<Offer>> {
    let (local_selector, python_selector) = super::local_selector(selector);
    let local = match packages::find(&root.join("plugins"), &local_selector) {
        Ok(p) => Some(p),
        Err(e) if !update && e.is::<packages::NotInstalled>() => None,
        Err(e) => return Err(e),
    };
    let explicit_source = selector.starts_with("pyro:") || selector.starts_with("modify:");
    {
        let name = bare_name(selector);
        let tracked =
            local.is_some() && pagermaid_catalog::local_versions(root)?.contains_key(name);
        let managed = local.is_some() && local_apt::managed_names(root)?.contains(name);
        ensure!(
            !(managed && (tracked || explicit_source)),
            "installed package belongs to a different or conflicting source"
        );
        if update && tracked {
            return Ok(catalog
                .lookup_update(&python_selector)
                .await?
                .map(Offer::Python));
        }
        if update && !managed {
            return Ok(None);
        }
        if !explicit_source && !tracked {
            let directory = root.to_owned();
            let name = name.to_owned();
            let offer =
                tokio::task::spawn_blocking(move || local_apt::resolve(&directory, &name, update))
                    .await??;
            if update || offer.is_some() {
                return Ok(offer.map(Offer::Distribution));
            }
            if local.is_some() {
                return Ok(local.map(Offer::Local));
            }
        }
        if let Some(offer) = catalog.lookup(&python_selector).await? {
            if local.is_none() || offer.installed {
                return Ok(Some(Offer::Python(offer)));
            }
        }
    }
    // An explicit historical dialect must never silently select another local package.
    if explicit_source {
        return Ok(None);
    }
    Ok(local.map(Offer::Local))
}

#[derive(Debug)]
pub(crate) enum StageFailure {
    Source,
    Files,
}

impl std::error::Error for StageFailure {}

impl std::fmt::Display for StageFailure {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::Source => "original source unavailable",
            Self::Files => "package or installed files could not be verified",
        })
    }
}

pub(crate) async fn stage(
    root: &Path,
    catalog: &Catalog,
    selector: &str,
    update: bool,
    changes: &mut Changes,
) -> Result<bool> {
    if !update {
        pagermaid_catalog::check_install_selector(selector)?;
    }
    let offer = resolve(root, catalog, selector, update)
        .await
        .context(StageFailure::Source)?;
    let offer = match offer {
        None if update => return Ok(false),
        None | Some(Offer::Local(_)) => return Err(anyhow::anyhow!(StageFailure::Source)),
        Some(offer) => offer,
    };
    offer
        .stage(root, catalog, update, changes)
        .await
        .context(StageFailure::Files)
}

/// Snapshot installed winners before staging. Keep delisted packages in the
/// batch so an entirely skipped batch gets the usual no-updates receipt.
pub(crate) async fn update_candidates(root: &Path, _catalog: &Catalog) -> Result<Vec<String>> {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || {
        let historical = pagermaid_catalog::local_versions(&root)?;
        let distributions = local_apt::managed_names(&root)?;
        Ok(inventory(&root)?
            .into_values()
            .filter(|p| {
                distributions.contains(&p.name)
                    || historical
                        .get(&p.name)
                        .copied()
                        .flatten()
                        .is_some_and(|v| v != 0.0)
            })
            .map(|p| p.name)
            .collect())
    })
    .await?
}

/// An exported install command contains only names, including when a locally
/// approved origin is an absolute private path.
pub(crate) async fn installed_names(root: &Path, _catalog: &Catalog) -> Result<Vec<String>> {
    let local = inventory(root)?;
    let historical = pagermaid_catalog::local_versions(root)?;
    let managed = local_apt::managed_names(root)?;
    let mut names = BTreeSet::new();
    if !managed.is_empty() {
        let directory = root.to_owned();
        let offers = tokio::task::spawn_blocking(move || local_apt::offers(&directory)).await??;
        for offer in offers {
            if managed.contains(&offer.name) && local.contains_key(&offer.name) {
                names.insert(offer.name);
            }
        }
    }
    for p in local.into_values() {
        if historical
            .get(&p.name)
            .copied()
            .flatten()
            .is_some_and(|v| v != 0.0)
        {
            names.insert(p.name);
        }
    }
    Ok(names.into_iter().collect())
}

pub(crate) fn source_urls(catalog: &Catalog) -> Vec<String> {
    let mut seen = BTreeSet::new();
    catalog
        .sources()
        .iter()
        .map(|s| s.url().to_owned())
        .filter(|url| seen.insert(url.clone()))
        .collect()
}

/// Resolve against the same numbered list shown to the owner. Store a URL
/// rather than a position so changing the list cannot silently retarget it.
pub(crate) fn preferred_url(catalog: &Catalog, selector: &str) -> Result<Option<String>> {
    if selector == "default" {
        return Ok(None);
    }
    let urls = source_urls(catalog);
    let selected = if let Ok(number) = selector.parse::<usize>() {
        number
            .checked_sub(1)
            .and_then(|index| urls.get(index))
            .cloned()
    } else {
        let url = CatalogSource::new(catalog.default_dialect(), selector)?;
        urls.into_iter().find(|value| value == url.url())
    };
    Ok(Some(
        selected.context("select a configured source by number or URL")?,
    ))
}

pub(crate) async fn set_preferred_source(root: &Path, url: Option<&str>) -> Result<()> {
    let data = root.join("data");
    let preferred = url.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        let services = pagermaid_services::Services::open(data)?;
        const KEY: &str = "plugin_preferred_source";
        match preferred {
            Some(url) => services.set_config(KEY, &url.into()),
            None => services.delete_config(KEY).map(|_| ()),
        }
    })
    .await?
}

/// A candidate must have at least one valid Python plugin.
pub(crate) async fn add_source(
    root: &Path,
    catalog: &Catalog,
    url: &str,
    requested: Option<&str>,
) -> Result<bool> {
    let source = CatalogSource::new(catalog.source_dialect(url), url)?;
    let url = source.url();
    let existing = catalog.sources().iter().find(|s| s.url() == url);
    catalog.probe_source(url).await?;
    let dialect = match requested {
        None => existing.map_or(source.dialect, |s| s.dialect),
        Some("pyro") => Dialect::Pyro,
        Some("modify") => Dialect::Modify,
        _ => bail!("unsupported Python source type"),
    };
    if existing.is_some() {
        return Ok(false);
    }
    let data = root.join("data");
    let url = url.to_owned();
    tokio::task::spawn_blocking(move || {
        let services = pagermaid_services::Services::open(data)?;
        services.change_plugin_source(&url, Some(dialect.as_str()))
    })
    .await?
}

pub(crate) async fn remove_source(root: &Path, catalog: &Catalog, url: &str) -> Result<bool> {
    let source = CatalogSource::new(catalog.source_dialect(url), url)?;
    let data = root.join("data");
    tokio::task::spawn_blocking(move || {
        pagermaid_services::Services::open(data)?.change_plugin_source(source.url(), None)
    })
    .await?
}
