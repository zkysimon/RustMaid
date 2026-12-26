//! Historical plugin management for one user-selected RustMaid instance.
//!
//! Create one [`Catalog`] per open instance and share its clones between owner-authorized
//! chat and Web handlers. A successful mutation changes files on disk. The caller controls
//! authorization and when the runtime reloads them. This crate never loads a plugin.
//!
//! [`Catalog::discover`] is offline. [`Catalog::list`] and [`Catalog::search`] reuse
//! feed indexes for 15 minutes; [`Catalog::refresh`] forces a new read. Feed status and
//! installed flags are separate: a disabled file is installed with `status == false`.

mod feed;
mod legacy;
mod settings;
mod store;
mod transaction;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
    time::{Duration, Instant},
};

use anyhow::{anyhow, ensure, Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

pub use feed::{CatalogSource, MODIFY_SOURCE, PYRO_SOURCE};
use feed::{Entry, Index, Selection};
pub use store::local_versions;
use store::{Files, RestorePoint, Snapshot, Store};

/// User-facing install selects a package by name. Qualified selectors remain
/// internal (for provenance) and work for existing package-management lookups.
pub fn check_install_selector(name: &str) -> Result<()> {
    ensure!(
        !name.contains(':'),
        "install by plugin name without a source-type prefix"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dialect {
    Pyro,
    Modify,
}

impl Dialect {
    fn from_name(value: &str) -> Option<Self> {
        match value {
            "pyro" => Some(Self::Pyro),
            "modify" => Some(Self::Modify),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pyro => "pyro",
            Self::Modify => "modify",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    pub dialect: Dialect,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl Origin {
    fn source(&self) -> Result<Option<CatalogSource>> {
        self.url
            .as_deref()
            .map(|url| CatalogSource::new(self.dialect, url))
            .transpose()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LocalPlugin {
    pub name: String,
    /// Whether the file is enabled on disk.
    pub status: bool,
    /// Whether plugins/version.json tracks this plugin.
    pub installed: bool,
    pub version: Option<f64>,
    /// Effective loader choice, which can differ from the catalog of origin.
    pub dialect: Option<Dialect>,
    pub origin: Option<Origin>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RemotePlugin {
    /// Web-compatible selector. A conflicting name includes its dialect.
    pub name: String,
    pub qualified_name: String,
    pub catalog_name: String,
    pub dialect: Dialect,
    pub remote_source: String,
    pub version: Option<f64>,
    pub section: String,
    pub maintainer: String,
    pub size: String,
    pub supported: bool,
    pub des: String,
    pub des_short: String,
    pub installed: bool,
    pub status: bool,
    /// Optional original feed flag consumed by the v1 Web model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listed_installed: Option<bool>,
    pub update_available: bool,
}

#[derive(Clone)]
pub struct Catalog {
    inner: Arc<Inner>,
    update_scope: Option<Arc<UpdateScope>>,
}

// An apt update has already picked its installed targets. A recorded origin
// is exact; a historical version-only install can use its highest-priority
// matching feed if that feed actually contains the package.
#[derive(Clone)]
pub(crate) struct UpdateTarget {
    source: CatalogSource,
    version: Option<f64>,
    exact: bool,
}

type Downloaded = std::result::Result<Vec<u8>, String>;

struct UpdateScope {
    targets: BTreeMap<String, UpdateTarget>,
    sources: Vec<CatalogSource>,
    index: tokio::sync::OnceCell<std::result::Result<Arc<Index>, String>>,
    downloads: Mutex<BTreeMap<String, Downloaded>>,
}

impl UpdateScope {
    fn verify(&self, snapshot: &Snapshot) -> Result<()> {
        let origin = snapshot.origin()?;
        let target = self.targets.get(&snapshot.name);
        let source = origin
            .as_ref()
            .and_then(|o| CatalogSource::new(o.dialect, o.url.as_deref()?).ok());
        ensure!(
            target.is_some_and(|target| {
                if target.exact {
                    source.as_ref() == Some(&target.source)
                } else {
                    origin.as_ref().is_none_or(|o| o.url.is_none())
                        && snapshot.local.as_ref().is_some_and(|local| {
                            local.installed
                                && local.dialect.or(snapshot.preference)
                                    == Some(target.source.dialect)
                        })
                }
            }),
            "installed catalog origin changed during update"
        );
        Ok(())
    }
}

/// A catalog mutation and an instance-bound rollback token. For removal, `plugin`
/// describes the removed file. Keep the token across a runtime reload, then call
/// [`Applied::accept`] on success or
/// [`Applied::rollback`] on failure. Cancellation drops the token and restores
/// the previous files before releasing it.
#[must_use = "accept or roll back the catalog mutation"]
pub struct Applied {
    pub plugin: LocalPlugin,
    pub qualified_name: String,
    catalog: Catalog,
    restore: Option<RestorePoint>,
}

impl Applied {
    pub fn changed(&self) -> bool {
        self.restore.as_ref().is_some_and(RestorePoint::changed)
    }

    pub fn accept(mut self) -> LocalPlugin {
        self.restore.take();
        self.plugin.clone()
    }

    /// Restore the exact previous file and manifest entries. If another operation
    /// has since changed this plugin, leave that newer state in place and return an error.
    pub async fn rollback(mut self) -> Result<()> {
        if let Some(restore) = self.restore.take().filter(RestorePoint::changed) {
            self.catalog
                .disk(move |files| files.restore(restore))
                .await?;
        }
        Ok(())
    }
}

impl Drop for Applied {
    fn drop(&mut self) {
        if let Some(restore) = self.restore.take().filter(RestorePoint::changed) {
            // The request may be cancelled while staging or awaiting the app's reload.
            // Complete the rollback here, including during async runtime shutdown.
            if let Err(error) = self
                .catalog
                .inner
                .with_files(|files| files.restore(restore))
            {
                eprintln!("could not restore cancelled catalog mutation: {error:#}");
            }
        }
    }
}

struct Inner {
    // Local inventory and removal only need filesystem authorization. Delay
    // TLS/proxy/client initialization until an actual remote feed/download.
    client: OnceLock<Client>,
    sources: Vec<CatalogSource>,
    default_dialect: Dialect,
    preferred: bool,
    store: Store,
    files_lock: Arc<Mutex<()>>,
    index: AsyncMutex<Option<(Instant, Arc<Index>)>>,
}

impl Inner {
    fn client(&self) -> Result<&Client> {
        if let Some(client) = self.client.get() {
            return Ok(client);
        }
        let client = Client::builder()
            .user_agent(concat!("pagermaid-catalog/", env!("CARGO_PKG_VERSION")))
            .redirect(feed::redirect_policy())
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(self.client.get_or_init(|| client))
    }

    fn with_files<T>(&self, operation: impl FnOnce(&Files<'_>) -> Result<T>) -> Result<T> {
        let _guard = self
            .files_lock
            .lock()
            .map_err(|_| anyhow!("catalog store lock poisoned"))?;
        operation(&self.store.files()?)
    }
}

// Separate chat and Web requests may open handles to the same instance. Serialize
// their filesystem operations without holding the gate across HTTP or a runtime reload.
fn instance_lock(root: &Path) -> Result<Arc<Mutex<()>>> {
    type Locks = BTreeMap<PathBuf, Weak<Mutex<()>>>;
    static LOCKS: OnceLock<Mutex<Locks>> = OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(Mutex::default)
        .lock()
        .map_err(|_| anyhow!("catalog lock registry poisoned"))?;
    locks.retain(|_, lock| lock.strong_count() != 0);
    if let Some(lock) = locks.get(root).and_then(Weak::upgrade) {
        return Ok(lock);
    }
    let lock = Arc::new(Mutex::new(()));
    locks.insert(root.to_owned(), Arc::downgrade(&lock));
    Ok(lock)
}

impl Catalog {
    /// Open an existing instance root. Read catalog mirrors and loader overrides from
    /// data/config.yml (or historical config.yml). Defaults to both official feeds.
    pub fn new(instance_root: impl AsRef<Path>) -> Result<Self> {
        Self::open(instance_root.as_ref(), None)
    }

    /// Use these feeds in priority order. This also supports explicitly configured mirrors.
    pub fn with_sources(
        instance_root: impl AsRef<Path>,
        sources: Vec<CatalogSource>,
    ) -> Result<Self> {
        Self::open(instance_root.as_ref(), Some(sources))
    }

    fn open(root: &Path, sources: Option<Vec<CatalogSource>>) -> Result<Self> {
        let root = root
            .canonicalize()
            .context("resolve selected instance root")?;
        let files_lock = instance_lock(&root)?;
        let (store, settings) = {
            let _guard = files_lock
                .lock()
                .map_err(|_| anyhow!("catalog store lock poisoned"))?;
            Store::open(&root)?
        };
        let (mut sources, preference) = match sources {
            Some(sources) => (sources, None),
            None => (
                settings.sources()?,
                settings.plugin_preferred_source.as_deref(),
            ),
        };
        let default_dialect = sources
            .first()
            .context("at least one catalog source is required")?
            .dialect;
        let preferred = CatalogSource::prioritize(&mut sources, preference);
        Ok(Self {
            inner: Arc::new(Inner {
                client: OnceLock::new(),
                sources,
                default_dialect,
                preferred,
                store,
                files_lock,
                index: AsyncMutex::new(None),
            }),
            update_scope: None,
        })
    }

    async fn disk<T, F>(&self, operation: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Files<'_>) -> Result<T> + Send + 'static,
    {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || inner.with_files(operation))
            .await
            .context("instance catalog operation failed")?
    }

    async fn remote_client(&self) -> Result<Client> {
        if let Some(client) = self.inner.client.get() {
            return Ok(client.clone());
        }
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || inner.client().cloned())
            .await
            .context("catalog HTTP client initialization failed")?
    }

    /// Use a command-local source index for an update whose targets all have
    /// recorded, still-configured URL + dialect identities or have a known
    /// legacy loader dialect. Missing legacy rows expand to full-index resolution
    /// (including unavailable-feed rules) without fetching any source twice.
    /// Never persist a partial index as the normal browse/install index.
    pub async fn scope_updates(&self, selectors: &[&str]) -> Self {
        let Some(names) = selectors
            .iter()
            .map(|s| split_selector(s).ok().map(|(_, name)| name.to_owned()))
            .collect::<Option<Vec<_>>>()
        else {
            return self.clone();
        };
        if names.is_empty() {
            return self.clone();
        }
        let sources = self.inner.sources.clone();
        let Ok(Some(targets)) = self
            .disk(move |files| files.planned_update_targets(&names, &sources))
            .await
        else {
            return self.clone();
        };
        if targets.is_empty()
            || selectors.iter().any(|selector| {
                split_selector(selector)
                    .ok()
                    .is_some_and(|(dialect, name)| {
                        dialect.is_some_and(|dialect| {
                            targets
                                .get(name)
                                .is_none_or(|target| target.source.dialect != dialect)
                        })
                    })
            })
        {
            return self.clone();
        }
        let sources = self
            .inner
            .sources
            .iter()
            .filter(|source| targets.values().any(|target| &target.source == *source))
            .cloned()
            .collect();
        Self {
            inner: self.inner.clone(),
            update_scope: Some(Arc::new(UpdateScope {
                targets,
                sources,
                index: tokio::sync::OnceCell::new(),
                downloads: Mutex::default(),
            })),
        }
    }

    /// For a batch with explicit installed origins, fetch only genuinely newer,
    /// verified candidates in parallel. The resulting bytes are command-local;
    /// staging still verifies the live files and publishes in the original order.
    /// Unknown provenance, local distributions and singleton changes retain the
    /// ordinary update path.
    pub async fn prefetch_updates(&self) {
        const PARALLEL: usize = 4;
        const CACHE_LIMIT: usize = 32 * 1024 * 1024;
        let Some(scope) = self.update_scope.clone() else {
            return;
        };
        if scope.targets.len() < 2 {
            return;
        }
        let Ok(index) = self.index(false).await else {
            return;
        };
        let entries: Vec<_> = scope
            .targets
            .iter()
            .filter_map(|(name, target)| {
                // Historical installations without a recorded URL can still use
                // the normal stage path. Only exact origins are prefetched.
                if !target.exact {
                    return None;
                }
                let entry = index.entry_from(name, &target.source)?;
                entry
                    .is_newer_version(target.version)
                    .then(|| entry.clone())
            })
            .collect();
        // No-op and single-file updates must not incur a second inventory scan
        // or a speculative download at all.
        if entries.len() < 2 {
            return;
        }
        let validation_scope = scope.clone();
        let Ok(entries) = self
            .disk(move |files| {
                Ok(entries
                    .into_iter()
                    .filter(|entry| {
                        let Ok(snapshot) = files.snapshot(&entry.row.name) else {
                            return false;
                        };
                        validation_scope.verify(&snapshot).is_ok()
                            && snapshot.check_contents().is_ok()
                            && snapshot
                                .local
                                .as_ref()
                                .is_some_and(|local| local.installed && entry.is_newer(local))
                    })
                    .collect::<Vec<_>>())
            })
            .await
        else {
            return;
        };
        if entries.len() < 2 {
            return;
        }
        let Ok(client) = self.remote_client().await else {
            return;
        };
        let mut todo = entries.into_iter();
        let mut jobs = tokio::task::JoinSet::<(String, Downloaded)>::new();
        let start = |jobs: &mut tokio::task::JoinSet<_>, entry: Entry| {
            let client = client.clone();
            jobs.spawn(async move {
                let bytes = entry
                    .download(&client)
                    .await
                    .map_err(|error| format!("{error:#}"));
                (entry.row.name, bytes)
            });
        };
        for entry in todo.by_ref().take(PARALLEL) {
            start(&mut jobs, entry);
        }
        let mut cache = BTreeMap::new();
        let mut retained = 0usize;
        let mut full = false;
        while let Some(result) = jobs.join_next().await {
            if let Ok((name, bytes)) = result {
                let size = bytes.as_ref().map_or(0, Vec::len);
                if size <= CACHE_LIMIT - retained {
                    retained += size;
                    cache.insert(name, bytes);
                } else {
                    // Won't retain more than the bounded cache (plus the at most
                    // PARALLEL bounded in-flight responses). Remaining bodies
                    // follow the ordinary serial download path.
                    full = true;
                }
            }
            if !full && retained < CACHE_LIMIT {
                if let Some(entry) = todo.next() {
                    start(&mut jobs, entry);
                }
            }
        }
        *scope.downloads.lock().unwrap_or_else(|e| e.into_inner()) = cache;
    }

    async fn index(&self, force: bool) -> Result<Arc<Index>> {
        if let Some(scope) = &self.update_scope {
            ensure!(!force, "cannot refresh an update-scoped catalog");
            let result = scope
                .index
                .get_or_init(|| async {
                    // Share both success and failure for this update command:
                    // a dead source must not trigger 28 identical 30s retries.
                    let fetch = async {
                        let client = self.remote_client().await?;
                        anyhow::Ok(Arc::new(
                            Index::fetch_updates(&client, &self.inner.sources, &scope.targets)
                                .await?,
                        ))
                    };
                    fetch.await.map_err(|error| format!("{error:#}"))
                })
                .await;
            return result
                .as_ref()
                .map(Arc::clone)
                .map_err(|error| anyhow!("{error}"));
        }
        let mut cache = self.inner.index.lock().await;
        if let Some((at, index)) = cache.as_ref() {
            if !force && at.elapsed() < Duration::from_secs(15 * 60) {
                return Ok(index.clone());
            }
        }
        // A forced refresh invalidates the old generation even if every feed is down.
        *cache = None;
        let client = self.remote_client().await?;
        let index = Arc::new(Index::fetch(&client, &self.inner.sources).await?);
        *cache = Some((Instant::now(), index.clone()));
        Ok(index)
    }

    /// Local active and disabled historical files in filename order, including manual installs.
    pub async fn discover(&self) -> Result<Vec<LocalPlugin>> {
        self.disk(|store| Ok(store.inventory()?.plugins.into_values().collect()))
            .await
    }

    async fn listing(&self, force: bool) -> Result<Vec<RemotePlugin>> {
        let index = self.index(force).await?;
        self.disk(move |store| Ok(index.list(&store.inventory()?)))
            .await
    }

    pub fn preferred_source(&self) -> Option<&str> {
        self.inner.preferred.then(|| self.inner.sources[0].url())
    }

    /// Feed priority must not change the fallback SDK for local files or new sources.
    pub fn default_dialect(&self) -> Dialect {
        self.inner.default_dialect
    }

    pub fn source_dialect(&self, url: &str) -> Dialect {
        settings::known_dialect(url).unwrap_or(self.default_dialect())
    }

    pub fn sources(&self) -> &[CatalogSource] {
        &self.inner.sources
    }

    /// Resolve a tracked update without switching origins. A removed feed or
    /// delisted package has no update. A failed fetch leaves the result unknown.
    pub async fn lookup_update(&self, selector: &str) -> Result<Option<RemotePlugin>> {
        let (dialect, name) = split_selector(selector)?;
        let name = name.to_owned();
        let scope = self.update_scope.clone();
        let (local, preference) = self
            .disk(move |files| {
                let snapshot = files.snapshot(&name)?;
                if let Some(scope) = scope.filter(|s| s.targets.contains_key(&name)) {
                    scope.verify(&snapshot)?;
                }
                let local = snapshot.local.context("plugin is not installed")?;
                ensure!(local.installed, "plugin has no catalog version record");
                Ok((local, snapshot.preference))
            })
            .await?;
        let origin = local.origin.as_ref();
        let source = origin.map(Origin::source).transpose()?.flatten();
        if let Some(source) = &source {
            ensure!(
                dialect.is_none_or(|d| d == source.dialect),
                "installed source dialect mismatch"
            );
            if !self.sources().contains(source) {
                return Ok(None);
            }
        }
        let index = self.index(false).await?;
        let selection = Selection::new(
            Some(&local),
            origin,
            preference,
            !index.unavailable.is_empty(),
        );
        let offer = index.describe(&local.name, None, Some(&local), selection);
        if let Some(offer) = &offer {
            ensure!(
                dialect.is_none_or(|d| d == offer.dialect),
                "installed source dialect mismatch"
            );
        }
        if offer.is_none() {
            ensure!(
                !index
                    .unavailable
                    .iter()
                    .any(|failed| source.as_ref().is_none_or(|s| s == failed)),
                "could not read installed plugin source"
            );
        }
        Ok(offer)
    }

    /// Use the same origin, loader preference and unavailable-feed rules as installation.
    pub async fn lookup(&self, selector: &str) -> Result<Option<RemotePlugin>> {
        let (dialect, name) = split_selector(selector)?;
        let name = name.to_owned();
        let index = self.index(false).await?;
        let scope = self.update_scope.clone();
        self.disk(move |files| {
            if index.group(&name).is_none() {
                return Ok(None);
            }
            let snapshot = files.snapshot(&name)?;
            let origin = snapshot.origin()?;
            if let Some(scope) = scope {
                scope.verify(&snapshot)?;
            }
            let local = snapshot.local.as_ref();
            let selection = Selection::new(
                local,
                origin.as_ref(),
                snapshot.preference,
                !index.unavailable.is_empty(),
            );
            Ok(index.describe(&name, dialect, local, selection))
        })
        .await
    }

    /// Stage an owner's local file without importing it, fetching code or activating a worker.
    pub async fn move_attachment(&self, relative: &Path, fallback: Dialect) -> Result<String> {
        let path = relative.to_owned();
        self.disk(move |files| files.move_attachment(&path, fallback))
            .await
    }

    /// Stage a newly selected Telegram file as a manual install, without giving
    /// an unrelated catalog permission to update it later.
    pub async fn install_attachment(&self, name: &str, bytes: Vec<u8>) -> Result<Applied> {
        ensure!(
            valid_name(name) && !name.ends_with("__init__") && !name.ends_with(".disabled"),
            "invalid standalone plugin name"
        );
        ensure!(
            (1..=16 * 1024 * 1024).contains(&bytes.len()),
            "invalid attachment size"
        );
        let name = name.to_owned();
        let catalog = self.clone();
        self.disk(move |files| {
            // Keep the bytes untouched. The worker chooses the SDK during normal import.
            let (plugin, restore) = files.save_attachment(&name, bytes, None, None)?;
            Ok(Applied {
                plugin,
                qualified_name: name,
                catalog,
                restore: Some(restore),
            })
        })
        .await
    }

    /// Export exactly one installed .py or .py.disabled file. No caller path is opened.
    pub async fn installed_file(&self, selector: &str) -> Result<(LocalPlugin, Vec<u8>)> {
        let (dialect, name) = split_selector(selector)?;
        let name = name.to_owned();
        let sources = self.inner.sources.clone();
        self.disk(move |files| files.verified_file(&name, dialect, &sources))
            .await
    }

    pub async fn list(&self) -> Result<Vec<RemotePlugin>> {
        self.listing(false).await
    }

    pub async fn refresh(&self) -> Result<Vec<RemotePlugin>> {
        self.listing(true).await
    }

    /// Sources missing from the latest successful (possibly partial) index.
    pub async fn unavailable_sources(&self) -> Vec<CatalogSource> {
        if let Some(scope) = &self.update_scope {
            return scope
                .index
                .get()
                .and_then(|r| r.as_ref().ok())
                .map(|i| i.unavailable.clone())
                .unwrap_or_else(|| scope.sources.clone());
        }
        let cache = self.inner.index.lock().await;
        cache
            .as_ref()
            .map(|(_, index)| index.unavailable.clone())
            .unwrap_or_default()
    }

    /// Case-insensitive regular expression over the public catalog names, as in apt search.
    pub async fn search(&self, pattern: &str) -> Result<Vec<RemotePlugin>> {
        let regex = regex::RegexBuilder::new(pattern)
            .case_insensitive(true)
            .build()
            .context("invalid plugin search pattern")?;
        Ok(self
            .list()
            .await?
            .into_iter()
            .filter(|p| regex.is_match(&p.name))
            .collect())
    }

    /// A new install is enabled. Replacing a catalog-managed plugin keeps its enabled state.
    /// An explicit qualified name can select the other catalog's version of the same file.
    pub async fn install(&self, selector: &str) -> Result<LocalPlugin> {
        Ok(self.install_reversible(selector).await?.accept())
    }

    /// Returns None for a current or pinned version. A qualified update must match
    /// the installed origin. Updates never recreate a missing file.
    pub async fn update(&self, selector: &str) -> Result<Option<LocalPlugin>> {
        let applied = self.update_reversible(selector).await?;
        let changed = applied.changed();
        Ok(changed.then_some(applied.accept()))
    }

    pub async fn install_reversible(&self, selector: &str) -> Result<Applied> {
        self.download(selector, false, None).await
    }

    pub async fn update_reversible(&self, selector: &str) -> Result<Applied> {
        self.download(selector, true, None).await
    }

    /// A catalog install must use the selected source's exact bytes.
    pub async fn install_matching_document(
        &self,
        selector: &str,
        document: &[u8],
    ) -> Result<Applied> {
        self.download(selector, false, Some(document)).await
    }

    async fn download(
        &self,
        selector: &str,
        update: bool,
        document: Option<&[u8]>,
    ) -> Result<Applied> {
        let (dialect, name) = split_selector(selector)?;
        let name = name.to_owned();
        let index = self.index(false).await?;
        let snapshot = self.disk(move |store| store.snapshot(&name)).await?;
        let group = index
            .group(&snapshot.name)
            .with_context(|| format!("plugin {selector:?} is unavailable"))?;
        let origin = snapshot.origin()?;
        if let Some(scope) = &self.update_scope {
            ensure!(
                update,
                "update-scoped catalog cannot install another source"
            );
            scope.verify(&snapshot)?;
        }
        let selection = Selection::new(
            snapshot.local.as_ref(),
            origin.as_ref(),
            snapshot.preference,
            !index.unavailable.is_empty(),
        );
        let entry = group
            .select(dialect, selection)
            .with_context(|| format!("catalog source for {selector:?} is unavailable"))?;
        let qualified_name = format!("{}:{}", entry.source.dialect.as_str(), entry.row.name);
        if update {
            let local = snapshot.local.as_ref().context("plugin is not installed")?;
            ensure!(local.installed, "plugin has no catalog version record");
            ensure!(
                group
                    .select(None, selection)
                    .is_some_and(|p| p.source == entry.source),
                "update would change the installed catalog source"
            );
            if !entry.is_newer(local) {
                return Ok(Applied {
                    plugin: local.clone(),
                    qualified_name,
                    catalog: self.clone(),
                    restore: None,
                });
            }
        } else if let Some(local) = &snapshot.local {
            ensure!(
                local.installed,
                "an unmanaged plugin already owns this filename"
            );
        }
        snapshot.check_contents()?;
        let prefetched = if update {
            self.update_scope.as_ref().and_then(|scope| {
                scope
                    .downloads
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&snapshot.name)
            })
        } else {
            None
        };
        let contents = match prefetched {
            Some(bytes) => bytes.map_err(|error| anyhow!("{error}"))?,
            None => {
                let client = self.remote_client().await?;
                entry.download(&client).await?
            }
        };
        ensure!(
            document.is_none_or(|expected| expected == contents),
            "attachment differs from the configured catalog package"
        );
        let entry = entry.clone();
        let catalog = self.clone();
        self.disk(move |store| {
            let (plugin, restore) = store.save(snapshot, &entry, contents)?;
            Ok(Applied {
                plugin,
                qualified_name,
                catalog,
                restore: Some(restore),
            })
        })
        .await
    }

    /// Enable or disable an existing local plugin without accessing the network.
    pub async fn set_enabled(&self, selector: &str, enabled: bool) -> Result<LocalPlugin> {
        let (dialect, name) = split_selector(selector)?;
        let name = name.to_owned();
        self.disk(move |store| store.set_enabled(&name, dialect, enabled))
            .await
    }

    /// Check source identity and contents, keep the inode, and restore its state if activation fails.
    pub async fn set_enabled_reversible(&self, selector: &str, enabled: bool) -> Result<Applied> {
        let (dialect, name) = split_selector(selector)?;
        let name = name.to_owned();
        let qualified_name = selector.to_owned();
        let catalog = self.clone();
        self.disk(move |store| {
            let (plugin, restore) =
                store.set_enabled_checked(&name, dialect, &catalog.inner.sources, enabled)?;
            Ok(Applied {
                plugin,
                qualified_name,
                catalog,
                restore,
            })
        })
        .await
    }

    /// Remove precisely the selected local file and its historical manifest records.
    pub async fn remove(&self, selector: &str) -> Result<()> {
        let (dialect, name) = split_selector(selector)?;
        let name = name.to_owned();
        self.disk(move |store| store.remove(&name, dialect, None, false).map(|_| ()))
            .await
    }

    /// Uninstall a catalog-owned historical file by its explicit dialect-qualified
    /// selector. Origin checking and removal work offline. Private files are retained.
    pub async fn remove_reversible(&self, selector: &str) -> Result<Applied> {
        self.remove_checked(selector, true).await
    }

    /// A synchronous legacy removal is idempotent, including an orphaned version record.
    pub async fn stage_removal(&self, selector: &str) -> Result<Option<Applied>> {
        let (dialect, name) = split_selector(selector)?;
        let name = name.to_owned();
        let qualified_name = selector.to_owned();
        let catalog = self.clone();
        self.disk(move |files| {
            let Some((plugin, restore)) =
                files.stage_removal(&name, dialect, &catalog.inner.sources)?
            else {
                return Ok(None);
            };
            Ok(Some(Applied {
                plugin,
                qualified_name,
                catalog,
                restore: Some(restore),
            }))
        })
        .await
    }

    /// Owner-selected local files may be manually installed. Catalog-owned files still
    /// require their configured source and unmodified bytes, including for bare selectors.
    pub async fn remove_local_reversible(&self, selector: &str) -> Result<Applied> {
        self.remove_checked(selector, false).await
    }

    async fn remove_checked(&self, selector: &str, catalog_only: bool) -> Result<Applied> {
        let (dialect, name) = split_selector(selector)?;
        ensure!(
            !catalog_only || dialect.is_some(),
            "catalog removal requires a dialect-qualified plugin name"
        );
        let name = name.to_owned();
        let qualified_name = selector.to_owned();
        let catalog = self.clone();
        self.disk(move |store| {
            let (plugin, restore) =
                store.remove(&name, dialect, Some(&catalog.inner.sources), catalog_only)?;
            Ok(Applied {
                plugin,
                qualified_name,
                catalog,
                restore: Some(restore),
            })
        })
        .await
    }
}

fn split_selector(selector: &str) -> Result<(Option<Dialect>, &str)> {
    let (dialect, name) = match selector.split_once(':') {
        Some((prefix, name)) => (
            Some(Dialect::from_name(prefix).context("unknown plugin dialect")?),
            name,
        ),
        None => (None, selector),
    };
    ensure!(valid_name(name), "invalid historical plugin filename");
    Ok((dialect, name))
}

/// Use the same single, portable filename component for URL segments, disk and manifests.
fn valid_name(name: &str) -> bool {
    if name.is_empty()
        || name.starts_with('.')
        || name.ends_with('.')
        || name.trim() != name
        || name.eq_ignore_ascii_case("__init__")
        || name.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*'])
        || name.chars().any(char::is_control)
    {
        return false;
    }
    // DOS device names also reserve every extension of the device, e.g. AUX.txt.py.
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "AUX" | "CON" | "PRN" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return false;
    }
    !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn content_sha256(contents: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(contents))
}

fn numeric(value: &serde_json::Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite())
}

#[cfg(test)]
mod local_client_tests {
    use super::*;

    #[tokio::test]
    async fn offline_removal_does_not_initialize_remote_client() -> Result<()> {
        let root = tempfile::tempdir()?;
        let catalog = Catalog::new(root.path())?;
        std::fs::write(root.path().join("plugins/local.py"), b"# local fixture")?;
        assert!(catalog.inner.client.get().is_none());
        let removed = catalog.remove_local_reversible("local").await?;
        assert!(catalog.inner.client.get().is_none());
        removed.rollback().await?;
        assert!(catalog.inner.client.get().is_none());
        assert!(root.path().join("plugins/local.py").is_file());
        Ok(())
    }

    #[test]
    #[ignore = "offline HTTP client initialization comparison, no requests"]
    fn local_catalog_open_client_benchmark() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut old = Vec::new();
        let mut new = Vec::new();
        for n in 0..31 {
            for baseline in if n % 2 == 0 {
                [true, false]
            } else {
                [false, true]
            } {
                let start = Instant::now();
                let catalog = Catalog::new(root.path())?;
                if baseline {
                    let _ = catalog.inner.client()?;
                }
                if baseline {
                    old.push(start.elapsed());
                } else {
                    new.push(start.elapsed());
                }
            }
        }
        old.sort();
        new.sort();
        println!("same local catalog n=31: eager HTTP client {:?}, deferred {:?}; HTTP client initializations 1->0, requests 0 both",old[15],new[15]);
        Ok(())
    }
}
