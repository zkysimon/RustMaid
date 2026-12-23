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
    local_apt, native_apt,
    packages::{self, Family, Package},
};

pub(crate) enum Offer {
    Native(native_apt::Offer),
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
            Self::Native(p) => &p.name,
            Self::Distribution(p) => &p.name,
            Self::Python(p) => bare_name(&p.qualified_name),
            Self::Local(p) => &p.name,
        }
    }

    pub(crate) fn version(&self) -> String {
        match self {
            Self::Native(p) => p.version.clone(),
            Self::Distribution(p) => p.version.clone(),
            Self::Python(p) => p
                .version
                .map_or_else(|| "None".to_owned(), |v| format!("{v:?}")),
            Self::Local(_) => "None".to_owned(),
        }
    }

    pub(crate) fn description(&self) -> &str {
        match self {
            Self::Native(p) => &p.description,
            Self::Distribution(p) => &p.description,
            Self::Python(p) => &p.des_short,
            Self::Local(_) => "",
        }
    }

    pub(crate) fn source(&self, _catalog: &Catalog) -> &str {
        match self {
            Self::Native(p) => &p.source,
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
        let (family, changed) = match self {
            Self::Native(p) => {
                let applied = native_apt::stage(root, catalog, &p, update).await?;
                let changed = applied.changed();
                changes.push_native_for(applied, name.clone());
                (Family::Native, changed)
            }
            Self::Distribution(p) => {
                // Keep publication synchronous with taking the undo token. Dropping
                // the requesting future must not detach a pending disk mutation.
                let applied = local_apt::stage(root, &p, update)?;
                let changed = applied.changed();
                changes.push_local_for(applied, name.clone());
                (Family::Legacy, changed)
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
                (Family::Legacy, changed)
            }
            Self::Local(p) => bail!("no configured source for {:?}", p.name),
        };
        if changed {
            changes.record_update(family, name);
        }
        Ok(changed)
    }
}

fn inventory(root: &Path) -> Result<BTreeMap<String, Package>> {
    let mut local = BTreeMap::new();
    // discover sorts by name, then native before Python, as in packages::find.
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
    let (native, python, distributions) = tokio::join!(
        native_apt::offers(root, catalog),
        catalog.list(),
        distributions
    );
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
        if !local
            .get(&p.name)
            .is_some_and(|l| l.family == Family::Native || historical.contains_key(&p.name))
        {
            rows.insert(p.name.clone(), Offer::Distribution(p));
        }
    }
    for p in reachable(native, &mut failure) {
        if !local
            .get(&p.name)
            .is_some_and(|l| l.family == Family::Legacy)
        {
            rows.insert(p.name.clone(), Offer::Native(p));
        }
    }
    for (name, package) in local {
        let matches = match (rows.get(&name), package.family) {
            (Some(Offer::Native(_)), Family::Native) => true,
            (Some(Offer::Distribution(_)), Family::Legacy) => true,
            (Some(Offer::Python(offer)), Family::Legacy) => {
                offer.installed && historical.contains_key(&name)
            }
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
    for_install: bool,
) -> Result<Option<Offer>> {
    let (local_selector, python_selector) = super::local_selector(selector);
    let local = match packages::find(&root.join("plugins"), &local_selector) {
        Ok(p) => Some(p),
        Err(e) if e.is::<packages::NotInstalled>() => None,
        Err(e) => return Err(e),
    };
    let family = match selector.split_once(':') {
        Some(("pm" | "native", _)) => Some(Family::Native),
        Some(("legacy" | "pyro" | "modify", _)) => Some(Family::Legacy),
        Some(_) => bail!("invalid plugin name"),
        None => local.as_ref().map(|p| p.family),
    };
    let native_selector = match family {
        // A native package and an existing .py have separate installation slots.
        // Only install can add the preferred package. An update always follows
        // the source of the installed winner.
        Some(Family::Legacy)
            if for_install && !selector.contains(':') && native_apt::is_native_id(selector) =>
        {
            Some(format!("pm:{selector}"))
        }
        Some(Family::Legacy) => None,
        _ => Some(local_selector),
    };
    if let Some(native_selector) = native_selector {
        if let Some(offer) = native_apt::lookup(root, catalog, &native_selector).await? {
            return Ok(Some(Offer::Native(offer)));
        }
    }
    let explicit_source = selector.starts_with("pyro:") || selector.starts_with("modify:");
    if family != Some(Family::Native) {
        let name = bare_name(selector);
        let tracked =
            local.is_some() && pagermaid_catalog::local_versions(root)?.contains_key(name);
        let managed = local.is_some() && local_apt::managed_names(root)?.contains(name);
        ensure!(
            !(managed && (tracked || explicit_source)),
            "installed package belongs to a different or conflicting source"
        );
        if !explicit_source && !tracked {
            let directory = root.to_owned();
            let name = name.to_owned();
            let offer =
                tokio::task::spawn_blocking(move || local_apt::lookup(&directory, &name)).await??;
            if let Some(offer) = offer {
                return Ok(Some(Offer::Distribution(offer)));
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
    if update {
        let (local_selector, _) = super::local_selector(selector);
        packages::find(&root.join("plugins"), &local_selector)?;
    } else {
        pagermaid_catalog::check_install_selector(selector)?;
    }
    let offer = resolve(root, catalog, selector, !update)
        .await
        .context(StageFailure::Source)?
        .context(StageFailure::Source)?;
    if matches!(offer, Offer::Local(_)) {
        return Err(anyhow::anyhow!(StageFailure::Source));
    }
    offer
        .stage(root, catalog, update, changes)
        .await
        .context(StageFailure::Files)
}

/// Snapshot the installed winners before staging any update. In particular a
/// missing source must produce a failed update instead of hiding its package.
pub(crate) async fn update_candidates(root: &Path, _catalog: &Catalog) -> Result<Vec<String>> {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || {
        let historical = pagermaid_catalog::local_versions(&root)?;
        let distributions = local_apt::managed_names(&root)?;
        Ok(inventory(&root)?
            .into_values()
            .filter(|p| {
                p.family == Family::Native
                    || distributions.contains(&p.name)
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
pub(crate) async fn installed_names(root: &Path, catalog: &Catalog) -> Result<Vec<String>> {
    let local = inventory(root)?;
    let historical = pagermaid_catalog::local_versions(root)?;
    let managed = local_apt::managed_names(root)?;
    let mut names = BTreeSet::new();
    if local.values().any(|p| p.family == Family::Native) {
        for p in native_apt::offers(root, catalog).await? {
            if local
                .get(&p.name)
                .is_some_and(|l| l.family == Family::Native)
            {
                names.insert(p.name);
            }
        }
    }
    if !managed.is_empty() {
        let directory = root.to_owned();
        let offers = tokio::task::spawn_blocking(move || local_apt::offers(&directory)).await??;
        for offer in offers {
            if managed.contains(&offer.name)
                && local
                    .get(&offer.name)
                    .is_some_and(|p| p.family == Family::Legacy)
            {
                names.insert(offer.name);
            }
        }
    }
    for p in local.into_values().filter(|p| p.family == Family::Legacy) {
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
        .chain(catalog.native_sources())
        .filter(|url| seen.insert(url.clone()))
        .collect()
}

/// Classify both formats from one response so a mixed feed is added atomically.
pub(crate) async fn add_source(
    root: &Path,
    catalog: &Catalog,
    url: &str,
    requested: Option<&str>,
) -> Result<bool> {
    let source = CatalogSource::new(catalog.source_dialect(url), url)?;
    let url = source.url();
    let existing = catalog.sources().iter().find(|s| s.url() == url);
    let has_native = catalog.native_sources().iter().any(|s| s == url);
    let probe = catalog.probe_source(url).await?;
    let native = !probe.native.is_empty();
    let historical = probe.historical;
    ensure!(native || historical, "empty plugin source");
    let dialect = match requested {
        None => existing.map_or(source.dialect, |s| s.dialect),
        Some("native") if native => source.dialect,
        Some("pyro") if historical => Dialect::Pyro,
        Some("modify") if historical => Dialect::Modify,
        _ => bail!("source does not contain the requested packages"),
    };
    if (!native || has_native) && (!historical || existing.is_some()) {
        return Ok(false);
    }
    let data = root.join("data");
    let url = url.to_owned();
    tokio::task::spawn_blocking(move || {
        let services = pagermaid_services::Services::open(data)?;
        if native && historical {
            services.add_mixed_plugin_source(&url, dialect.as_str())
        } else {
            let kind = if native { "native" } else { dialect.as_str() };
            services.change_plugin_source(&url, Some(kind))
        }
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
