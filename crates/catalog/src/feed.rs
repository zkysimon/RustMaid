use std::collections::{BTreeMap, BTreeSet};

use anyhow::{anyhow, ensure, Context, Result};
use reqwest::{Client, Response, StatusCode, Url};
use serde::{Deserialize, Deserializer};

use crate::{
    numeric, store::Inventory, valid_name, Dialect, LocalPlugin, Origin, RemotePlugin, UpdateTarget,
};

pub const PYRO_SOURCE: &str = "https://v2.xtaolabs.com/";
pub const MODIFY_SOURCE: &str = "https://v1.xtaolabs.com/";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CatalogSource {
    pub dialect: Dialect,
    base: Url,
}

impl CatalogSource {
    /// The URL is a directory containing list.json. Plain HTTP is supported for local fixtures.
    pub fn new(dialect: Dialect, directory_url: &str) -> Result<Self> {
        Ok(Self {
            dialect,
            base: parse_directory(directory_url)?,
        })
    }

    pub fn url(&self) -> &str {
        self.base.as_str()
    }

    /// Promote an existing feed by URL, preserving the order of every other feed.
    /// A stale preference never adds a new source to the list.
    pub fn prioritize(sources: &mut [Self], preferred: Option<&str>) -> bool {
        let Some(url) = preferred.and_then(|value| parse_directory(value).ok()) else {
            return false;
        };
        let Some(index) = sources.iter().position(|s| s.base == url) else {
            return false;
        };
        sources[..=index].rotate_right(1);
        true
    }

    async fn entries(&self, client: &Client) -> Result<Vec<Entry>> {
        let response = historical_get(client, child_url(&self.base, &["list.json"])).await?;
        let mut names = BTreeSet::new();
        Ok(read_list(response)
            .await?
            .into_iter()
            .filter_map(Row::historical)
            .filter(|row| names.insert(row.name.clone()))
            .map(|row| Entry {
                source: self.clone(),
                row,
            })
            .collect())
    }
}

pub(crate) fn parse_directory(directory_url: &str) -> Result<Url> {
    let normalized = format!("{}/", directory_url.trim_end_matches('/'));
    let base = Url::parse(&normalized).context("invalid catalog directory URL")?;
    ensure!(
        base.host().is_some() && !base.cannot_be_a_base(),
        "expected a catalog directory URL"
    );
    ensure!(
        base.username().is_empty()
            && base.password().is_none()
            && base.query().is_none()
            && base.fragment().is_none(),
        "expected a plain catalog directory URL"
    );
    ensure!(
        allowed_url(&base),
        "catalog URLs require HTTPS or loopback HTTP"
    );
    Ok(base)
}

pub(crate) fn child_url(base: &Url, segments: &[&str]) -> Url {
    let mut url = base.clone();
    url.path_segments_mut()
        .expect("validated hierarchical URL")
        .pop_if_empty()
        .extend(segments.iter().copied());
    url
}

pub(crate) async fn read_list(response: Response) -> Result<Vec<serde_json::Value>> {
    #[derive(Deserialize)]
    struct Feed {
        list: Vec<serde_json::Value>,
    }
    let bytes = read_response(response, 8 * 1024 * 1024).await?;
    let feed: Feed =
        serde_json::from_slice(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes))
            .context("invalid list.json")?;
    Ok(feed.list)
}

// Only actual historical Python downloads opt in to following redirects. Candidate source probes never follow redirects.
tokio::task_local! { static HISTORICAL_GET: (); }

async fn historical_get(client: &Client, url: Url) -> Result<Response> {
    Ok(HISTORICAL_GET.scope((), client.get(url).send()).await?)
}

pub(crate) fn redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if HISTORICAL_GET.try_with(|_| ()).is_err()
            || attempt.previous().len() >= 10
            || !allowed_url(attempt.url())
            || (attempt.url().scheme() == "http"
                && attempt.previous().iter().any(|u| u.scheme() == "https"))
        {
            attempt.stop()
        } else {
            attempt.follow()
        }
    })
}

impl crate::Catalog {
    /// Check the candidate at its exact URL, without following redirects or fetching code.
    pub async fn probe_source(&self, url: &str) -> Result<()> {
        let base = parse_directory(url)?;
        let response = self
            .remote_client()
            .await?
            .get(child_url(&base, &["list.json"]))
            .send()
            .await?;
        ensure!(
            read_list(response)
                .await?
                .into_iter()
                .any(|v| Row::historical(v).is_some()),
            "empty or unsupported Python catalog index"
        );
        Ok(())
    }
}

fn allowed_url(url: &Url) -> bool {
    if url.scheme() == "https" {
        return true;
    }
    url.scheme() == "http"
        && url.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        })
}

pub(crate) async fn read_response(mut response: Response, limit: usize) -> Result<Vec<u8>> {
    ensure!(
        response.status() == StatusCode::OK,
        "catalog returned HTTP {}",
        response.status()
    );
    ensure!(
        response.content_length().is_none_or(|n| n <= limit as u64),
        "catalog response exceeds byte limit"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            chunk.len() <= limit - bytes.len(),
            "catalog response exceeds byte limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Row {
    pub name: String,
    #[serde(deserialize_with = "version")]
    pub version: Option<f64>,
    section: String,
    maintainer: String,
    size: String,
    supported: bool,
    #[serde(default)]
    installed: serde_json::Value,
    #[serde(default)]
    des: String,
    #[serde(default, alias = "des-short")]
    des_short: String,
}

impl Row {
    pub(crate) fn historical(value: serde_json::Value) -> Option<Self> {
        if value.get("manifest_sha256").is_some() || value.get("wasm_sha256").is_some() {
            return None;
        }
        let row: Self = serde_json::from_value(value).ok()?;
        valid_name(&row.name).then_some(row)
    }
}

// Old RemotePlugin models accept bools, 0/1 and the usual boolean strings.
// An optional display flag must not invalidate an otherwise usable catalog entry.
fn listed_installed(value: &serde_json::Value) -> Option<bool> {
    if let Some(value) = value.as_bool() {
        return Some(value);
    }
    if let Some(number) = value.as_f64() {
        return match number {
            0.0 => Some(false),
            1.0 => Some(true),
            _ => None,
        };
    }
    match value.as_str()?.to_ascii_lowercase().as_str() {
        "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
        "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
        _ => None,
    }
}

fn version<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    use serde::de::Error;
    let value = serde_json::Value::deserialize(d)?;
    if value.is_null() {
        Ok(None)
    } else {
        numeric(&value)
            .map(Some)
            .ok_or_else(|| D::Error::custom("expected a finite version"))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub source: CatalogSource,
    pub row: Row,
}

impl Entry {
    pub fn is_newer(&self, local: &LocalPlugin) -> bool {
        self.is_newer_version(local.version)
    }

    pub fn is_newer_version(&self, version: Option<f64>) -> bool {
        matches!((version, self.row.version), (Some(old), Some(new)) if old != 0.0 && new != 0.0 && old < new)
    }

    pub async fn download(&self, client: &Client) -> Result<Vec<u8>> {
        let name = &self.row.name;
        let mut response =
            historical_get(client, child_url(&self.source.base, &[name, "main.py"])).await?;
        if response.status() == StatusCode::NOT_FOUND {
            response = historical_get(
                client,
                child_url(&self.source.base, &[&format!("{name}.py")]),
            )
            .await?;
        }
        read_response(response, 16 * 1024 * 1024).await
    }
}

/// Explicit loader settings prefer a matching feed if one exists. A dialect
/// inferred from pre-merge source is evidence of provenance and must not fall
/// back to a different SDK. An unavailable feed also makes fallback unsafe.
#[derive(Clone, Copy)]
pub(crate) struct Selection<'a> {
    origin: Option<&'a Origin>,
    dialect: Option<Dialect>,
    hold: bool,
}

impl<'a> Selection<'a> {
    pub fn new(
        local: Option<&LocalPlugin>,
        origin: Option<&'a Origin>,
        configured: Option<Dialect>,
        incomplete: bool,
    ) -> Self {
        let dialect = local.and_then(|p| p.dialect).or(configured);
        let inferred = configured.is_none() && dialect.is_some();
        let hold = local.is_some_and(|p| p.installed) && (incomplete || inferred);
        Self {
            origin,
            dialect,
            hold,
        }
    }
}

#[derive(Default)]
pub(crate) struct Group(Vec<Entry>);

impl Group {
    fn by_source(&self, origin: &Origin) -> Option<&Entry> {
        let recorded = CatalogSource::new(origin.dialect, origin.url.as_deref()?).ok()?;
        self.0.iter().find(|p| p.source == recorded)
    }

    pub fn select(&self, dialect: Option<Dialect>, selection: Selection<'_>) -> Option<&Entry> {
        let installed = selection.origin.and_then(|o| self.by_source(o));
        if let Some(dialect) = dialect {
            return installed
                .filter(|p| p.source.dialect == dialect)
                .or_else(|| self.0.iter().find(|p| p.source.dialect == dialect));
        }
        if selection.origin.is_some_and(|o| o.url.is_some()) {
            return installed;
        }
        if let Some(dialect) = selection.dialect {
            let preferred = self.0.iter().find(|p| p.source.dialect == dialect);
            // A version-only legacy install may outlive the index that supplied it.
            if preferred.is_some() || selection.hold {
                return preferred;
            }
        }
        if selection.hold {
            None
        } else {
            self.0.first()
        }
    }
}

pub(crate) struct Index {
    groups: BTreeMap<String, Group>,
    order: Vec<(String, Dialect)>,
    pub unavailable: Vec<CatalogSource>,
}

type Feeds = BTreeMap<usize, (CatalogSource, Result<Vec<Entry>>)>;

impl Index {
    fn start_feeds(
        jobs: &mut tokio::task::JoinSet<(usize, CatalogSource, Result<Vec<Entry>>)>,
        client: &Client,
        sources: &[CatalogSource],
        positions: impl IntoIterator<Item = usize>,
    ) {
        for position in positions {
            let source = sources[position].clone();
            let client = client.clone();
            jobs.spawn(async move {
                let result = source.entries(&client).await;
                (position, source, result)
            });
        }
    }

    async fn finish_feeds(
        mut jobs: tokio::task::JoinSet<(usize, CatalogSource, Result<Vec<Entry>>)>,
        mut feeds: Feeds,
    ) -> Result<Self> {
        while let Some(result) = jobs.join_next().await {
            let (position, source, entries) = result?;
            feeds.insert(position, (source, entries));
        }
        Self::assemble(feeds)
    }

    pub async fn fetch(client: &Client, sources: &[CatalogSource]) -> Result<Self> {
        let mut jobs = tokio::task::JoinSet::new();
        Self::start_feeds(&mut jobs, client, sources, 0..sources.len());
        Self::finish_feeds(jobs, Feeds::new()).await
    }

    pub async fn fetch_updates(
        client: &Client,
        sources: &[CatalogSource],
        targets: &BTreeMap<String, UpdateTarget>,
    ) -> Result<Self> {
        let planned: BTreeSet<_> = sources
            .iter()
            .enumerate()
            .filter_map(|(i, source)| {
                targets
                    .values()
                    .any(|target| &target.source == source)
                    .then_some(i)
            })
            .collect();
        let remaining: Vec<_> = (0..sources.len())
            .filter(|i| !planned.contains(i))
            .collect();
        let mut jobs = tokio::task::JoinSet::new();
        Self::start_feeds(&mut jobs, client, sources, planned.iter().copied());
        if remaining.is_empty() || targets.values().all(|t| t.exact) {
            return Self::finish_feeds(jobs, Feeds::new()).await;
        }
        // Version-only installs can usually be resolved by their first feed.
        // Start the other requests after a short grace interval if that feed is
        // slow, so fallback cannot stack two full HTTP timeouts. Once all
        // planned sources establish the necessary rows, drop the other jobs;
        // unlike missing-row fallback, their results cannot change selection.
        let grace = tokio::time::sleep(std::time::Duration::from_millis(250));
        tokio::pin!(grace);
        let mut pending = planned.len();
        let mut fallback_started = false;
        let mut need_full = false;
        let mut feeds = Feeds::new();
        while pending != 0 {
            tokio::select! {
                result = jobs.join_next() => {
                    let (position, source, entries) = result.context("missing update feed job")??;
                    if planned.contains(&position) {
                        pending -= 1;
                        need_full |= targets.iter().any(|(name, target)| {
                            !target.exact && target.source == source
                                && !entries.as_ref().is_ok_and(|entries|
                                    entries.iter().any(|entry| &entry.row.name == name))
                        });
                    }
                    feeds.insert(position, (source, entries));
                }
                _ = &mut grace, if !fallback_started => {
                    Self::start_feeds(&mut jobs, client, sources, remaining.iter().copied());
                    fallback_started = true;
                }
            }
            if need_full {
                if !fallback_started {
                    Self::start_feeds(&mut jobs, client, sources, remaining.iter().copied());
                }
                return Self::finish_feeds(jobs, feeds).await;
            }
        }
        feeds.retain(|i, _| planned.contains(i));
        drop(jobs);
        Self::assemble(feeds)
    }

    fn assemble(feeds: Feeds) -> Result<Self> {
        let source_count = feeds.len();
        let mut index = Self {
            groups: BTreeMap::new(),
            order: Vec::new(),
            unavailable: Vec::new(),
        };
        let mut first_error = None;
        for (source, entries) in feeds.into_values() {
            match entries {
                Ok(entries) => {
                    for entry in entries {
                        let name = &entry.row.name;
                        let group = index.groups.entry(name.clone()).or_default();
                        if !group.0.iter().any(|p| p.source.dialect == source.dialect) {
                            index.order.push((name.clone(), source.dialect));
                        }
                        group.0.push(entry);
                    }
                }
                Err(error) => {
                    first_error
                        .get_or_insert_with(|| error.context(format!("read {}", source.url())));
                    index.unavailable.push(source);
                }
            }
        }
        if index.unavailable.len() == source_count {
            return Err(first_error.unwrap_or_else(|| anyhow!("no catalog feeds are configured")));
        }
        Ok(index)
    }

    pub fn group(&self, name: &str) -> Option<&Group> {
        self.groups.get(name)
    }

    pub fn entry_from(&self, name: &str, source: &CatalogSource) -> Option<&Entry> {
        self.group(name)?
            .0
            .iter()
            .find(|entry| &entry.source == source)
    }

    pub fn describe(
        &self,
        name: &str,
        requested: Option<Dialect>,
        local: Option<&LocalPlugin>,
        selection: Selection<'_>,
    ) -> Option<RemotePlugin> {
        let group = self.group(name)?;
        let entry = group.select(requested, selection)?;
        let dialect = entry.source.dialect;
        let row = &entry.row;
        let qualified_name = format!("{}:{name}", dialect.as_str());
        let unique = group.0.iter().all(|p| p.source.dialect == dialect);
        let selected = group
            .select(None, selection)
            .is_some_and(|p| p.source == entry.source);
        let catalog_name = if unique && selected {
            name.to_owned()
        } else {
            qualified_name.to_owned()
        };
        let installed = selected && local.is_some();
        Some(RemotePlugin {
            name: catalog_name.clone(),
            qualified_name,
            catalog_name,
            dialect,
            remote_source: entry.source.url().to_owned(),
            version: row.version,
            section: row.section.clone(),
            maintainer: row.maintainer.clone(),
            size: row.size.clone(),
            supported: row.supported,
            des: row.des.clone(),
            des_short: row.des_short.clone(),
            installed,
            listed_installed: listed_installed(&row.installed),
            status: installed && local.is_some_and(|p| p.status),
            update_available: installed && local.is_some_and(|p| entry.is_newer(p)),
        })
    }

    pub fn list(&self, inventory: &Inventory) -> Vec<RemotePlugin> {
        self.order
            .iter()
            .map(|(name, dialect)| {
                let local = inventory.plugins.get(name);
                let selection = Selection::new(
                    local,
                    inventory.origins.get(name),
                    inventory.choices.get(name).copied(),
                    !self.unavailable.is_empty(),
                );
                self.describe(name, Some(*dialect), local, selection)
                    .expect("indexed dialect")
            })
            .collect()
    }
}
