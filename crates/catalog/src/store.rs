use std::{collections::BTreeMap, io::ErrorKind, path::Path};

use anyhow::{bail, ensure, Context, Result};
use cap_fs_ext::DirExt;
use cap_std::{
    ambient_authority,
    fs::{Dir, Permissions},
};
use serde_json::{json, Map, Value};

use crate::{
    content_sha256,
    feed::Entry,
    legacy, numeric,
    settings::Settings,
    transaction::{read_file, Transaction},
    valid_name, CatalogSource, Dialect, LocalPlugin, Origin, UpdateTarget,
};

pub(crate) struct Store {
    root: Dir,
    overrides: BTreeMap<String, Dialect>,
}

pub(crate) struct Files<'a> {
    root: &'a Dir,
    plugins: Dir,
    data: Dir,
    overrides: &'a BTreeMap<String, Dialect>,
}

pub(crate) struct Inventory {
    pub plugins: BTreeMap<String, LocalPlugin>,
    pub choices: BTreeMap<String, Dialect>,
    pub origins: BTreeMap<String, Origin>,
}

impl Store {
    pub fn open(path: &Path) -> Result<(Self, Settings)> {
        let root = Dir::open_ambient_dir(path, ambient_authority())
            .context("open selected instance directory")?;
        for name in ["data", "plugins"] {
            match root.create_dir(name) {
                Ok(()) => (),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
                Err(e) => {
                    return Err(e).with_context(|| format!("create instance {name} directory"))
                }
            }
            root.open_dir_nofollow(name)
                .with_context(|| format!("open instance {name} directory"))?;
        }
        let data = root.open_dir_nofollow("data")?;
        let bytes = match read_file(&data, "config.yml")? {
            Some(data) => Some(data),
            None => read_file(&root, "config.yml")?,
        };
        let settings: Settings = match bytes {
            Some(bytes) => serde_yaml_ng::from_slice(&bytes)
                .context("read catalog settings from instance config.yml")?,
            None => Settings::default(),
        };
        let overrides = settings.overrides();
        Ok((Self { root, overrides }, settings))
    }

    pub fn files(&self) -> Result<Files<'_>> {
        Ok(Files {
            root: &self.root,
            plugins: self
                .root
                .open_dir_nofollow("plugins")
                .context("open instance plugins directory")?,
            data: self
                .root
                .open_dir_nofollow("data")
                .context("open instance data directory")?,
            overrides: &self.overrides,
        })
    }
}

struct Document {
    bytes: Option<Vec<u8>>,
    entries: Map<String, Value>,
    changed: bool,
}

impl Document {
    fn read(dir: &Dir, name: &str) -> Result<Self> {
        Self::from_bytes(name, read_file(dir, name)?)
    }

    fn from_bytes(name: &str, bytes: Option<Vec<u8>>) -> Result<Self> {
        let entries = match &bytes {
            Some(data) => {
                serde_json::from_slice(data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(data))
                    .with_context(|| format!("expected a JSON mapping in {name}"))?
            }
            None => Map::new(),
        };
        Ok(Self {
            bytes,
            entries,
            changed: false,
        })
    }

    fn set(&mut self, name: &str, value: Value) {
        if self.entries.get(name) != Some(&value) {
            self.entries.insert(name.to_owned(), value);
            self.changed = true;
        }
    }

    fn remove(&mut self, name: &str) {
        self.changed |= self.entries.remove(name).is_some();
    }

    fn stage<'d>(
        &self,
        tx: &mut Transaction<'d>,
        dir: &'d Dir,
        name: &'static str,
    ) -> Result<Option<ManifestBackup>> {
        if !self.changed {
            return Ok(None);
        }
        let published = serde_json::to_vec_pretty(&self.entries)?;
        tx.stage(dir, name, self.bytes.as_deref(), Some(&published))?;
        Ok(Some(ManifestBackup {
            name,
            prior: self.bytes.clone(),
            published,
        }))
    }
}

/// Read only the version index for the package listing. Local Web
/// queries do not need to open plugin code, parse mirrors or build an HTTP client.
pub fn local_versions(root: &Path) -> Result<BTreeMap<String, Option<f64>>> {
    let root = root.canonicalize()?;
    let lock = crate::instance_lock(&root)?;
    let _guard = lock
        .lock()
        .map_err(|_| anyhow::anyhow!("catalog store lock poisoned"))?;
    let dir = Dir::open_ambient_dir(root, ambient_authority())?.open_dir_nofollow("plugins")?;
    let versions = Document::read(&dir, "version.json")?;
    Ok(versions
        .entries
        .into_iter()
        .map(|(name, value)| (name, numeric(&value)))
        .collect())
}

struct Manifests {
    versions: Document,
    origins: Document,
    dialects: Document,
    legacy: Document,
}

impl Manifests {
    fn read(files: &Files<'_>) -> Result<Self> {
        Ok(Self {
            versions: Document::read(&files.plugins, "version.json")?,
            origins: Document::read(&files.data, "plugin_catalog_sources.json")?,
            dialects: Document::read(&files.data, "plugin_dialects.json")?,
            legacy: Document::read(&files.data, "plugin_origins.json")?,
        })
    }

    fn stage<'d>(
        &self,
        tx: &mut Transaction<'d>,
        files: &'d Files<'_>,
    ) -> Result<Vec<ManifestBackup>> {
        let backups = [
            self.versions.stage(tx, &files.plugins, "version.json")?,
            self.origins
                .stage(tx, &files.data, "plugin_catalog_sources.json")?,
            self.dialects
                .stage(tx, &files.data, "plugin_dialects.json")?,
            self.legacy.stage(tx, &files.data, "plugin_origins.json")?,
        ];
        Ok(backups.into_iter().flatten().collect())
    }

    fn records(&self, name: &str) -> Records {
        Records {
            version: self.versions.entries.get(name).cloned(),
            origin: self.origins.entries.get(name).cloned(),
            dialect: self.dialects.entries.get(name).cloned(),
            legacy: self.legacy.entries.get(name).cloned(),
        }
    }
}

#[derive(Clone, PartialEq)]
struct Records {
    version: Option<Value>,
    origin: Option<Value>,
    dialect: Option<Value>,
    legacy: Option<Value>,
}

fn dialect(value: &Value) -> Option<Dialect> {
    Dialect::from_name(value.as_str()?)
}

impl Records {
    fn choice(&self) -> Option<Dialect> {
        self.dialect
            .as_ref()
            .and_then(dialect)
            .or_else(|| self.legacy.as_ref().and_then(dialect))
    }

    fn origin(&self) -> Result<Option<Origin>> {
        // A malformed origin must never silently turn an update into a repository switch.
        self.origin
            .as_ref()
            .map(|v| serde_json::from_value(v.clone()))
            .transpose()
            .context("invalid plugin catalog origin record")
    }

    // Older catalog records identified an automatic loader choice by matching its
    // source dialect. New records also retain pre-existing manual values, even
    // when a user chose the same dialect as the source or a YAML override wins.
    fn manual_loader(&self, configured: Option<Dialect>) -> Result<Option<Value>> {
        let origin = self.origin.as_ref();
        if let Some(published) = origin.and_then(|o| o.get("managed_loader_dialect")) {
            if self.dialect.as_ref() == Some(published) {
                return Ok(origin.and_then(|o| o.get("prior_loader_override")).cloned());
            }
        } else if let Some(origin) = self.origin()? {
            let choice = self.dialect.as_ref().and_then(dialect);
            if origin.url.is_some() && choice == Some(origin.dialect) && choice != configured {
                return Ok(None);
            }
        }
        Ok(self.dialect.clone())
    }

    fn model(
        &self,
        name: &str,
        status: bool,
        override_: Option<Dialect>,
        contents: &[u8],
    ) -> Result<LocalPlugin> {
        let origin = self.origin()?;
        let choice = override_
            .or_else(|| self.choice())
            .or_else(|| origin.as_ref().map(|o| o.dialect))
            .or_else(|| legacy::source_dialect(contents));
        Ok(LocalPlugin {
            name: name.to_owned(),
            status,
            installed: self.version.is_some(),
            version: self.version.as_ref().and_then(numeric),
            dialect: choice,
            origin,
        })
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct Snapshot {
    pub name: String,
    pub local: Option<LocalPlugin>,
    pub preference: Option<Dialect>,
    contents: Option<Vec<u8>>,
    records: Records,
}

pub(crate) struct RestorePoint {
    prior: Snapshot,
    published: Snapshot,
    manifests: Vec<ManifestBackup>,
    removed_permissions: Option<Permissions>,
}

impl RestorePoint {
    pub fn changed(&self) -> bool {
        self.prior != self.published || !self.manifests.is_empty()
    }
}

struct ManifestBackup {
    name: &'static str,
    prior: Option<Vec<u8>>,
    published: Vec<u8>,
}

impl ManifestBackup {
    fn restore<'d>(
        self,
        tx: &mut Transaction<'d>,
        files: &'d Files<'_>,
        plugin: &str,
    ) -> Result<()> {
        let dir = if self.name == "version.json" {
            &files.plugins
        } else {
            &files.data
        };
        let mut current = Document::read(dir, self.name)?;
        if current.bytes.as_deref() == Some(self.published.as_slice()) {
            // Preserve absence, formatting, BOM and all values exactly as found.
            tx.stage(
                dir,
                self.name,
                current.bytes.as_deref(),
                self.prior.as_deref(),
            )?;
        } else {
            // Unrelated edits made by another install during reload still belong to the user.
            let mut original = Document::from_bytes(self.name, self.prior)?;
            match original.entries.remove(plugin) {
                Some(value) => current.set(plugin, value),
                None => current.remove(plugin),
            }
            current.stage(tx, dir, self.name)?;
        }
        Ok(())
    }
}

impl Snapshot {
    /// Historical records have no content digest. New installs record the bytes
    /// in the origin object so subsequent updates can preserve locally edited code.
    pub fn check_contents(&self) -> Result<()> {
        if let (Some(bytes), Some(recorded)) = (
            self.contents.as_deref(),
            self.records
                .origin
                .as_ref()
                .and_then(|o| o.get("installed_sha256")),
        ) {
            ensure!(
                recorded.as_str() == Some(content_sha256(bytes).as_str()),
                "installed plugin has local edits; preserving its file"
            );
        }
        Ok(())
    }

    pub fn origin(&self) -> Result<Option<Origin>> {
        self.records.origin()
    }

    fn verified(
        &self,
        qualifier: Option<Dialect>,
        sources: &[CatalogSource],
    ) -> Result<&LocalPlugin> {
        let plugin = self.selected(qualifier)?;
        self.check_contents()?;
        if let Some(origin) = &plugin.origin {
            if let Some(url) = &origin.url {
                ensure!(
                    sources.contains(&CatalogSource::new(origin.dialect, url)?),
                    "installed plugin belongs to another catalog source"
                );
            }
        }
        Ok(plugin)
    }

    fn selected(&self, qualifier: Option<Dialect>) -> Result<&LocalPlugin> {
        let local = self
            .local
            .as_ref()
            .context("historical plugin is not installed")?;
        let source = local.origin.as_ref().map(|o| o.dialect).or(local.dialect);
        ensure!(
            qualifier.is_none() || qualifier == source,
            "local plugin belongs to a different or unknown dialect"
        );
        Ok(local)
    }
}

fn filename(name: &str, enabled: bool) -> String {
    if enabled {
        format!("{name}.py")
    } else {
        format!("{name}.py.disabled")
    }
}

impl Files<'_> {
    pub fn inventory(&self) -> Result<Inventory> {
        let maps = Manifests::read(self)?;
        let mut choices = BTreeMap::new();
        for doc in [&maps.legacy, &maps.dialects] {
            choices.extend(
                doc.entries
                    .iter()
                    .filter_map(|(k, v)| Some((k.clone(), dialect(v)?))),
            );
        }
        choices.extend(self.overrides.clone());
        let mut plugins = BTreeMap::new();
        for entry in self.plugins.entries()? {
            let entry = entry?;
            let filename = entry.file_name();
            let Some(filename) = filename.to_str() else {
                continue;
            };
            let (base, enabled) = filename
                .strip_suffix(".disabled")
                .map_or((filename, true), |n| (n, false));
            let Some(name) = base.strip_suffix(".py").filter(|n| valid_name(n)) else {
                continue;
            };
            if !entry.file_type()?.is_file() || (!enabled && plugins.contains_key(name)) {
                continue;
            }
            let records = maps.records(name);
            let preference = choices.get(name).copied();
            // Most managed plugins already have an explicit dialect. Only inspect source
            // for historical or manual files whose provenance is otherwise unknown.
            let contents = if preference.is_none() && records.origin.is_none() {
                read_file(&self.plugins, filename)?
                    .context("plugin disappeared during discovery")?
            } else {
                Vec::new()
            };
            plugins.insert(
                name.to_owned(),
                records.model(name, enabled, preference, &contents)?,
            );
        }
        let origins = maps
            .origins
            .entries
            .iter()
            .filter_map(|(name, value)| {
                Some((name.clone(), serde_json::from_value(value.clone()).ok()?))
            })
            .collect();
        Ok(Inventory {
            plugins,
            choices,
            origins,
        })
    }

    pub fn snapshot(&self, name: &str) -> Result<Snapshot> {
        self.inspect(name, &Manifests::read(self)?)
    }

    /// Read installed source identities once; only infer the first dialect
    /// candidate for a version-only install. Its source is not changed until
    /// the usual resolution and publication transaction succeeds.
    pub fn planned_update_targets(
        &self,
        names: &[String],
        configured: &[CatalogSource],
    ) -> Result<Option<BTreeMap<String, UpdateTarget>>> {
        let maps = Manifests::read(self)?;
        let mut origins = BTreeMap::new();
        for name in names {
            let records = maps.records(name);
            if records.version.is_none() {
                return Ok(None);
            }
            let source = records
                .origin()?
                .as_ref()
                .map(Origin::source)
                .transpose()?
                .flatten();
            let (source, exact) = if let Some(source) = source {
                if !configured.contains(&source) {
                    // Removing an origin does not require querying unrelated
                    // feeds for the remaining packages in this batch.
                    continue;
                }
                (source, true)
            } else {
                let snapshot = self.inspect(name, &maps)?;
                let Some(dialect) = snapshot
                    .local
                    .as_ref()
                    .filter(|local| local.installed)
                    .and_then(|local| local.dialect.or(snapshot.preference))
                else {
                    return Ok(None);
                };
                let Some(source) = configured.iter().find(|s| s.dialect == dialect) else {
                    return Ok(None);
                };
                (source.clone(), false)
            };
            origins.insert(
                name.clone(),
                UpdateTarget {
                    source,
                    version: records.version.as_ref().and_then(numeric),
                    exact,
                },
            );
        }
        Ok(Some(origins))
    }

    /// Move one explicitly selected local Python file and all of its manifests together.
    /// Directory handles, bounded no-follow reads and the same transaction as catalog
    /// installation prevent a path change or publication failure from consuming the source.
    pub fn move_attachment(&self, relative: &Path, fallback: Dialect) -> Result<String> {
        use std::path::Component;
        let parts: Vec<_> = relative.components().collect();
        let (from, filename) = match parts.as_slice() {
            [Component::Normal(file)] => (self.root.try_clone()?, file),
            [Component::Normal(dir), Component::Normal(file)] if *dir == "downloads" => {
                (self.root.open_dir_nofollow(dir)?, file)
            }
            _ => bail!("select a local plugin in this instance root or downloads directory"),
        };
        let filename = filename.to_str().context("expected a UTF-8 filename")?;
        let name = filename
            .strip_suffix(".disabled")
            .unwrap_or(filename)
            .strip_suffix(".py")
            .filter(|name| valid_name(name))
            .context("expected a portable .py or .py.disabled filename")?;
        let bytes = crate::transaction::read_checked(&from, filename, Some(16 * 1024 * 1024))?
            .context("selected attachment does not exist")?;
        let derived = legacy::parsed_dialect(&bytes)?.unwrap_or(fallback);
        self.save_attachment(
            name,
            bytes,
            Some(derived),
            Some((&from, !filename.ends_with(".disabled"))),
        )?;
        Ok(name.to_owned())
    }

    /// Manual attachments have a loader but no HTTP origin or update version.
    pub fn save_attachment(
        &self,
        name: &str,
        bytes: Vec<u8>,
        derived: Option<Dialect>,
        local_move: Option<(&Dir, bool)>,
    ) -> Result<(LocalPlugin, RestorePoint)> {
        self.check_package_directory(name)?;
        let mut maps = Manifests::read(self)?;
        let prior = self.inspect_limited(name, &maps, Some(16 * 1024 * 1024))?;
        let configured = self.overrides.get(name).copied();
        let (enabled, manual) = if let Some((_, enabled)) = local_move {
            ensure!(
                prior.local.is_none(),
                "a plugin already owns this filename; remove it explicitly"
            );
            ensure!(
                prior.records.version.is_none() && prior.origin()?.is_none(),
                "existing catalog metadata owns this filename"
            );
            let manual = prior
                .records
                .dialect
                .clone()
                .or(prior.records.legacy.clone());
            (enabled, manual)
        } else {
            // A reply replaces the selected single file, never its upstream
            // distribution. Keep the user's loader overrides and disabled state.
            prior.check_contents()?;
            let enabled = prior.local.as_ref().is_none_or(|plugin| plugin.status);
            maps.versions.remove(name);
            (enabled, prior.records.manual_loader(configured)?)
        };
        let loader = configured
            .or_else(|| manual.as_ref().and_then(dialect))
            .or(derived);
        // Unpinned manual files follow the worker's normal auto-detection.
        // Keep an origin for the file digest, without writing a forced SDK.
        let mut origin = json!({"dialect":derived.or(loader).unwrap_or(Dialect::Pyro), "managed_loader_dialect":loader});
        if local_move.is_none() {
            origin["installed_sha256"] = json!(content_sha256(&bytes));
        }
        if let Some(manual) = manual {
            origin["prior_loader_override"] = manual;
        }
        if let Some(loader) = loader {
            maps.dialects.set(name, json!(loader));
        } else {
            maps.dialects.remove(name);
        }
        maps.origins.set(name, origin);
        maps.legacy.remove(name);
        self.publish(
            prior,
            maps,
            bytes,
            enabled,
            loader.unwrap_or(Dialect::Pyro),
            local_move.map(|(dir, _)| dir),
        )
    }

    fn check_package_directory(&self, name: &str) -> Result<()> {
        for dirname in [name.to_owned(), format!("{name}.disabled")] {
            let entry = match self.plugins.symlink_metadata(&dirname) {
                Ok(meta) if meta.is_dir() => self.plugins.open_dir_nofollow(&dirname)?,
                Ok(_) => continue,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            match entry.symlink_metadata("plugin.toml") {
                // A retired component lives in a separate directory and cannot
                // shadow a Python file of the same name.
                Ok(_) => continue,
                Err(e) if e.kind() == ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
            match entry.symlink_metadata("__init__.py") {
                Ok(_) => bail!("a Python directory package already owns {name:?}"),
                Err(e) if e.kind() == ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    pub fn verified_file(
        &self,
        name: &str,
        qualifier: Option<Dialect>,
        sources: &[CatalogSource],
    ) -> Result<(LocalPlugin, Vec<u8>)> {
        let snapshot =
            self.inspect_limited(name, &Manifests::read(self)?, Some(16 * 1024 * 1024))?;
        let mut plugin = snapshot.verified(qualifier, sources)?.clone();
        let bytes = snapshot.contents.context("missing plugin file")?;
        // Only a later request for file metadata needs an SDK hint. Installation
        // and rollback never parse the selected Telegram attachment.
        if snapshot.preference.is_none() && plugin.origin.as_ref().is_some_and(|o| o.url.is_none())
        {
            plugin.dialect = legacy::verified_source_dialect(&bytes).or(plugin.dialect);
        }
        Ok((plugin, bytes))
    }

    fn inspect(&self, name: &str, maps: &Manifests) -> Result<Snapshot> {
        self.inspect_limited(name, maps, None)
    }

    fn inspect_limited(
        &self,
        name: &str,
        maps: &Manifests,
        limit: Option<u64>,
    ) -> Result<Snapshot> {
        let active_name = filename(name, true);
        let disabled_name = filename(name, false);
        let active = crate::transaction::read_checked(&self.plugins, &active_name, limit)?;
        let disabled = crate::transaction::read_checked(&self.plugins, &disabled_name, limit)?;
        let (enabled, contents) = match (active, disabled) {
            (Some(_), Some(_)) => bail!("both enabled and disabled copies of {name:?} exist"),
            (Some(data), None) => (true, Some(data)),
            (None, other) => (false, other),
        };
        let records = maps.records(name);
        let preference = self
            .overrides
            .get(name)
            .copied()
            .or_else(|| records.choice());
        let local = if let Some(data) = &contents {
            // On case-insensitive volumes and Windows 8.3 aliases, two strings may open
            // the same file but index different manifest keys. Only its real name may mutate it.
            let actual = if enabled { active_name } else { disabled_name };
            let mut entries = self.plugins.entries()?;
            ensure!(
                entries.try_fold(false, |seen, e| {
                    Ok::<_, std::io::Error>(seen || e?.file_name() == actual.as_str())
                })?,
                "the filename is an alias of another local plugin"
            );
            Some(records.model(name, enabled, preference, data)?)
        } else {
            None
        };
        Ok(Snapshot {
            name: name.to_owned(),
            local,
            preference,
            contents,
            records,
        })
    }

    pub fn save(
        &self,
        expected: Snapshot,
        entry: &Entry,
        contents: Vec<u8>,
    ) -> Result<(LocalPlugin, RestorePoint)> {
        let name = &expected.name;
        let mut maps = Manifests::read(self)?;
        let current = self.inspect(name, &maps)?;
        ensure!(
            current == expected,
            "local plugin or version metadata changed during download"
        );
        if current.local.is_none() {
            self.check_package_directory(name)?;
        }
        let enabled = current.local.as_ref().is_none_or(|local| local.status);
        let origin = current.records.origin()?;
        let configured = self.overrides.get(name).copied();
        let manual = current.records.manual_loader(configured)?;
        let legacy_choice = current.records.legacy.as_ref().and_then(dialect);
        let same_origin = origin.as_ref().is_some_and(|origin| {
            origin.dialect == entry.source.dialect
                && origin.url.as_deref() == Some(entry.source.url())
        });
        // The URL/type pair identifies the catalog for future updates; it is
        // not evidence that a particular plugin imports that catalog's SDK.
        let loader = configured
            .or_else(|| manual.as_ref().and_then(dialect))
            .or_else(|| legacy::verified_source_dialect(&contents))
            .or_else(|| {
                legacy_choice.filter(|choice| Some(*choice) != origin.as_ref().map(|o| o.dialect))
            })
            .or_else(|| {
                if same_origin {
                    current.local.as_ref().and_then(|plugin| plugin.dialect)
                } else {
                    None
                }
            })
            .unwrap_or(entry.source.dialect);
        let mut source = current
            .records
            .origin
            .as_ref()
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        source.insert("managed_loader_dialect".to_owned(), json!(loader));
        match manual {
            Some(value) => {
                source.insert("prior_loader_override".to_owned(), value);
            }
            None => {
                source.remove("prior_loader_override");
            }
        }
        source.insert("dialect".to_owned(), json!(entry.source.dialect));
        source.insert("url".to_owned(), json!(entry.source.url()));
        source.insert(
            "installed_sha256".to_owned(),
            json!(content_sha256(&contents)),
        );
        maps.origins.set(name, Value::Object(source));
        maps.versions.set(name, json!(entry.row.version));
        maps.dialects.set(name, json!(loader));
        // A matching legacy origin is superseded by the catalog source record.
        // Keep a differing historical choice for the loader and future reinstalls.
        if legacy_choice.is_some_and(|choice| {
            choice == entry.source.dialect || origin.as_ref().is_some_and(|o| o.dialect == choice)
        }) {
            maps.legacy.remove(name);
        }

        self.publish(expected, maps, contents, enabled, loader, None)
    }

    fn publish(
        &self,
        expected: Snapshot,
        maps: Manifests,
        contents: Vec<u8>,
        enabled: bool,
        loader: Dialect,
        move_from: Option<&Dir>,
    ) -> Result<(LocalPlugin, RestorePoint)> {
        let name = &expected.name;
        let saved = maps
            .records(name)
            .model(name, enabled, Some(loader), &contents)?;
        let mut tx = Transaction::default();
        tx.stage(
            &self.plugins,
            &filename(name, enabled),
            expected.contents.as_deref(),
            Some(&contents),
        )?;
        let manifests = maps.stage(&mut tx, self)?;
        if let Some(from) = move_from {
            tx.stage(from, &filename(name, enabled), Some(&contents), None)?;
        }
        let records = maps.records(name);
        let published = Snapshot {
            name: name.to_owned(),
            local: Some(saved.clone()),
            preference: self
                .overrides
                .get(name)
                .copied()
                .or_else(|| records.choice()),
            contents: Some(contents),
            records,
        };
        tx.commit()?;
        Ok((
            saved,
            RestorePoint {
                prior: expected,
                published,
                manifests,
                removed_permissions: None,
            },
        ))
    }

    pub fn restore(&self, point: RestorePoint) -> Result<()> {
        let current = self.snapshot(&point.prior.name)?;
        ensure!(
            current == point.published,
            "plugin changed since publication; cannot undo a later edit"
        );
        if let (Some(now), Some(prior)) = (&current.local, &point.prior.local) {
            if now.status != prior.status {
                self.toggle(&current, prior.status)?;
                return Ok(());
            }
        }
        let local = current
            .local
            .as_ref()
            .or(point.prior.local.as_ref())
            .context("no plugin file in restore point")?;
        let mut tx = Transaction::default();
        tx.stage_with_permissions(
            &self.plugins,
            &filename(&current.name, local.status),
            current.contents.as_deref(),
            point.prior.contents.as_deref(),
            point.removed_permissions,
        )?;
        for manifest in point.manifests {
            manifest.restore(&mut tx, self, &current.name)?;
        }
        tx.commit()
    }

    pub fn set_enabled(
        &self,
        name: &str,
        qualifier: Option<Dialect>,
        enabled: bool,
    ) -> Result<LocalPlugin> {
        let snapshot = self.snapshot(name)?;
        let mut plugin = snapshot.selected(qualifier)?.clone();
        if plugin.status != enabled {
            self.toggle(&snapshot, enabled)?;
            plugin.status = enabled;
        }
        Ok(plugin)
    }

    pub fn set_enabled_checked(
        &self,
        name: &str,
        qualifier: Option<Dialect>,
        sources: &[CatalogSource],
        enabled: bool,
    ) -> Result<(LocalPlugin, Option<RestorePoint>)> {
        let prior = self.inspect_limited(name, &Manifests::read(self)?, Some(16 * 1024 * 1024))?;
        let mut plugin = prior.verified(qualifier, sources)?.clone();
        if plugin.status == enabled {
            return Ok((plugin, None));
        }
        self.toggle(&prior, enabled)?;
        plugin.status = enabled;
        let mut published = prior.clone();
        published.local = Some(plugin.clone());
        Ok((
            plugin,
            Some(RestorePoint {
                prior,
                published,
                manifests: vec![],
                removed_permissions: None,
            }),
        ))
    }

    fn toggle(&self, snapshot: &Snapshot, enabled: bool) -> Result<()> {
        let name = &snapshot.name;
        let source = filename(name, !enabled);
        let destination = filename(name, enabled);
        // Preserve permissions and timestamps, and never replace a concurrently created copy.
        self.plugins
            .hard_link(&source, &self.plugins, &destination)?;
        // Check the bytes of the inode actually linked before removing the old name.
        let unlink_source = || -> Result<()> {
            ensure!(
                read_file(&self.plugins, &destination)? == snapshot.contents,
                "plugin changed while toggling"
            );
            self.plugins.remove_file(&source)?;
            Ok(())
        };
        if let Err(error) = unlink_source() {
            self.plugins
                .remove_file(&destination)
                .with_context(|| format!("undo failed toggle of {name:?} ({error})"))?;
            return Err(error).context("toggle historical plugin");
        }
        Ok(())
    }

    /// The historical synchronous helper also forgets an orphaned install
    /// record. Preserve independently configured loader choices.
    pub fn stage_removal(
        &self,
        name: &str,
        qualifier: Option<Dialect>,
        sources: &[CatalogSource],
    ) -> Result<Option<(LocalPlugin, RestorePoint)>> {
        let mut maps = Manifests::read(self)?;
        let snapshot = self.inspect(name, &maps)?;
        if snapshot.local.is_some() {
            return self
                .remove_snapshot(maps, snapshot, qualifier, Some(sources), false)
                .map(Some);
        }
        let origin = snapshot.origin()?;
        if origin.is_none() && snapshot.records.version.is_none() {
            return Ok(None);
        }
        let kind = origin
            .as_ref()
            .map(|o| o.dialect)
            .or_else(|| snapshot.records.choice());
        ensure!(
            qualifier.is_none() || qualifier == kind,
            "install record belongs to a different or unknown dialect"
        );
        if let Some(origin) = origin {
            if let Some(url) = origin.url {
                ensure!(
                    sources.contains(&CatalogSource::new(origin.dialect, &url)?),
                    "install record belongs to another catalog source"
                );
            }
        }
        self.clear_records(&mut maps, &snapshot, kind)?;
        let mut tx = Transaction::default();
        maps.stage(&mut tx, self)?;
        tx.commit()?;
        Ok(None)
    }

    fn clear_records(
        &self,
        maps: &mut Manifests,
        snapshot: &Snapshot,
        catalog_dialect: Option<Dialect>,
    ) -> Result<()> {
        let name = &snapshot.name;
        maps.versions.remove(name);
        maps.origins.remove(name);
        let configured = self.overrides.get(name).copied();
        match snapshot.records.manual_loader(configured)? {
            Some(value) => maps.dialects.set(name, value),
            None => maps.dialects.remove(name),
        }
        let legacy_choice = snapshot.records.legacy.as_ref().and_then(dialect);
        if legacy_choice.is_some() && legacy_choice == catalog_dialect {
            maps.legacy.remove(name);
        }
        Ok(())
    }

    pub fn remove(
        &self,
        name: &str,
        qualifier: Option<Dialect>,
        catalogs: Option<&[CatalogSource]>,
        catalog_only: bool,
    ) -> Result<(LocalPlugin, RestorePoint)> {
        let maps = Manifests::read(self)?;
        let snapshot = self.inspect(name, &maps)?;
        self.remove_snapshot(maps, snapshot, qualifier, catalogs, catalog_only)
    }

    fn remove_snapshot(
        &self,
        mut maps: Manifests,
        snapshot: Snapshot,
        qualifier: Option<Dialect>,
        catalogs: Option<&[CatalogSource]>,
        catalog_only: bool,
    ) -> Result<(LocalPlugin, RestorePoint)> {
        let name = snapshot.name.as_str();
        let plugin = snapshot
            .local
            .as_ref()
            .context("historical plugin is not installed")?
            .clone();
        let origin = snapshot.origin()?;
        let legacy_choice = snapshot.records.legacy.as_ref().and_then(dialect);
        let catalog_dialect = match origin.as_ref() {
            Some(o) if o.url.as_ref().is_some_and(|u| !u.is_empty()) => Some(o.dialect),
            Some(_) => None, // A manual attachment, even if its SDK is recognizable.
            None if plugin.installed => legacy_choice.or_else(|| {
                snapshot
                    .contents
                    .as_deref()
                    .and_then(legacy::source_dialect)
            }),
            None => None,
        };
        if catalogs.is_some() {
            snapshot.check_contents()?;
        }
        if let Some(catalogs) =
            catalogs.filter(|_| catalog_only || origin.as_ref().is_some_and(|o| o.url.is_some()))
        {
            let requested = qualifier
                .or(catalog_dialect)
                .context("expected a catalog origin")?;
            ensure!(
                plugin.installed && catalog_dialect == Some(requested),
                "installed catalog origin does not match the requested dialect"
            );
            if let Some(url) = origin.as_ref().and_then(|o| o.url.as_deref()) {
                let recorded = CatalogSource::new(requested, url)?;
                ensure!(
                    catalogs.contains(&recorded),
                    "installed plugin belongs to another catalog source"
                );
            } else {
                ensure!(
                    catalogs.iter().any(|s| s.dialect == requested),
                    "installed catalog is not configured"
                );
            }
        } else {
            snapshot.selected(qualifier)?;
        }
        let path = filename(name, plugin.status);
        let removed_permissions = self.plugins.symlink_metadata(&path)?.permissions();
        let mut tx = Transaction::default();
        tx.stage(&self.plugins, &path, snapshot.contents.as_deref(), None)?;
        self.clear_records(&mut maps, &snapshot, catalog_dialect)?;
        let manifests = maps.stage(&mut tx, self)?;
        let records = maps.records(name);
        let published = Snapshot {
            name: name.to_owned(),
            local: None,
            preference: self
                .overrides
                .get(name)
                .copied()
                .or_else(|| records.choice()),
            contents: None,
            records,
        };
        tx.commit()?;
        Ok((
            plugin,
            RestorePoint {
                prior: snapshot,
                published,
                manifests,
                removed_permissions: Some(removed_permissions),
            },
        ))
    }
}
