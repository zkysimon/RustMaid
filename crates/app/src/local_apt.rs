//! Local Python distributions come from an instance's packages/ or an explicit CLI
//! selection. The receipt pins that origin and the exact files approved at install.
mod receipt;
mod transaction;

use std::{
    collections::{BTreeMap, BTreeSet},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Mutex,
};

use anyhow::{bail, ensure, Context, Result};
use cap_std::fs::Dir;

use crate::{
    package_exchange::{read_python_source, PythonArtifact},
    packages::{self, open_child, open_directory},
};

use receipt::{Origin, Receipt, Snapshot};
pub(crate) use transaction::LocalChange;
use transaction::Tree;

static PUBLICATION: Mutex<()> = Mutex::new(());

fn not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == ErrorKind::NotFound)
}

fn filename(path: &Path) -> Result<&str> {
    path.file_name()
        .and_then(|s| s.to_str())
        .context("invalid Python package filename")
}

fn package_name(slot: &str, directory: bool) -> Result<&str> {
    let base = slot.strip_suffix(".disabled").unwrap_or(slot);
    let name = if directory {
        ensure!(
            !base.eq_ignore_ascii_case("version.json"),
            "version.json is the installed catalog index"
        );
        base
    } else {
        let name = base
            .strip_suffix(".py")
            .context("expected a Python plugin filename")?;
        ensure!(
            !name.ends_with("__init__"),
            "a package initializer is not a standalone plugin"
        );
        name
    };
    packages::valid_name(name)?;
    Ok(name)
}

#[derive(Clone, Debug)]
pub(crate) struct Offer {
    pub name: String,
    pub version: String,
    pub description: String,
    pub source: String,
    path: PathBuf,
    origin: Origin,
    snapshot: Snapshot,
}

impl Offer {
    /// Only the local CLI may introduce a host path.
    pub(crate) fn from_path(path: &Path) -> Result<Self> {
        let path = std::path::absolute(path)?;
        let origin = Origin::local(&path)?;
        Self::load(&path, origin)
    }

    fn load(path: &Path, origin: Origin) -> Result<Self> {
        let snapshot = Snapshot::of(&origin.read(path)?);
        let name = package_name(origin.slot()?, snapshot.directory())?.to_owned();
        Ok(Self {
            name,
            version: snapshot.version()?,
            description: if snapshot.directory() {
                "Python package"
            } else {
                "Python plugin"
            }
            .into(),
            source: match origin {
                Origin::Instance(_) => "instance packages",
                Origin::Path(_) => "local path",
                Origin::Archive(_) => "local archive",
            }
            .into(),
            path: path.to_owned(),
            origin,
            snapshot,
        })
    }

    pub(crate) fn artifact(&self) -> Result<PythonArtifact> {
        let artifact = self.origin.read(&self.path)?;
        ensure!(
            Snapshot::of(&artifact) == self.snapshot,
            "Python distribution changed after selection"
        );
        Ok(artifact)
    }
}

fn source_boundary(root: &Path, path: &Path) -> Result<()> {
    // Canonical paths are used only to exclude overlapping locations. All actual
    // reads, including subsequent reads from a receipt, refuse links component by component.
    let parent = open_directory(path.parent().context("missing source parent")?)?;
    let leaf = filename(path)?;
    if parent.symlink_metadata(leaf)?.is_dir() {
        open_child(&parent, leaf)?;
    } else {
        packages::inspect_file(&parent, leaf, crate::package_exchange::LIMIT)?;
    }
    let source = path.canonicalize()?;
    let plugins = root.join("plugins").canonicalize()?;
    #[cfg(windows)]
    let (source, plugins) = (
        PathBuf::from(source.to_string_lossy().to_lowercase()),
        PathBuf::from(plugins.to_string_lossy().to_lowercase()),
    );
    ensure!(
        !source.starts_with(&plugins) && !plugins.starts_with(&source),
        "installed plugins cannot be their own distribution source"
    );
    Ok(())
}

fn lookup_in(root: &Path, plugins: &Dir, name: &str, update: bool) -> Result<Option<Offer>> {
    packages::valid_name(name)?;
    if let Some((record, _)) = Receipt::read(plugins, name)? {
        let path = record.origin.path(root);
        match source_boundary(root, &path) {
            Err(error) if update && not_found(&error) => return Ok(None),
            result => result.context("original Python package source is unavailable")?,
        }
        let offer = Offer::load(&path, record.origin)?;
        ensure!(
            offer.name == name && offer.snapshot.directory() == record.snapshot.directory(),
            "original Python source changed package identity"
        );
        return Ok(Some(offer));
    }
    // An unmanaged file has no approved origin, even if packages/ has a homonym.
    if update {
        return Ok(None);
    }
    let base = root.join("packages");
    let dir = match open_directory(&base) {
        Ok(dir) => dir,
        Err(e) if not_found(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut found = None;
    for (slot, directory) in slots(name) {
        if !pagermaid_user_commands::is_package_component(&slot) {
            continue;
        }
        let meta = match dir.symlink_metadata(&slot) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        ensure!(
            meta.is_dir() || meta.is_file(),
            "unsafe Python source entry"
        );
        if meta.is_dir() != directory {
            continue;
        }
        if directory {
            let child = open_child(&dir, &slot)?;
            // Do not consider leftover alpha.3 component directories as local Python sources.
            match child.symlink_metadata("plugin.toml") {
                Ok(_) => continue,
                Err(e) if e.kind() == ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
            match child.symlink_metadata("__init__.py") {
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                result => {
                    result?;
                }
            }
        }
        ensure!(
            found.is_none(),
            "multiple Python distributions for {name:?}"
        );
        let path = base.join(&slot);
        source_boundary(root, &path)?;
        found = Some(Offer::load(&path, Origin::Instance(slot))?);
    }
    Ok(found)
}

fn slots(name: &str) -> [(String, bool); 4] {
    [
        (format!("{name}.py"), false),
        (format!("{name}.py.disabled"), false),
        (name.to_owned(), true),
        (format!("{name}.disabled"), true),
    ]
}

pub(crate) fn lookup(root: &Path, name: &str) -> Result<Option<Offer>> {
    resolve(root, name, false)
}

pub(crate) fn resolve(root: &Path, name: &str, update: bool) -> Result<Option<Offer>> {
    let name = match name.split_once(':') {
        Some(("legacy", name)) => name,
        Some(("pyro" | "modify", _)) => return Ok(None),
        Some(_) => bail!("invalid Python package selector"),
        None => name,
    };
    packages::valid_name(name)?;
    let _guard = PUBLICATION.lock().unwrap_or_else(|e| e.into_inner());
    lookup_in(root, &open_directory(&root.join("plugins"))?, name, update)
}

/// Status reads the approved revision without reopening the original distribution.
pub(crate) fn installed_version(root: &Path, name: &str) -> Result<Option<String>> {
    packages::valid_name(name)?;
    let _guard = PUBLICATION.lock().unwrap_or_else(|e| e.into_inner());
    let plugins = open_directory(&root.join("plugins"))?;
    Receipt::read(&plugins, name)?
        .map(|(receipt, _)| receipt.snapshot.version())
        .transpose()
}

/// A selected package's receipt key is its name's digest. Read and validate
/// that exact record; unrelated receipts cannot authorize this package.
pub(crate) fn is_managed(root: &Path, name: &str) -> Result<bool> {
    packages::valid_name(name)?;
    let _guard = PUBLICATION.lock().unwrap_or_else(|e| e.into_inner());
    Ok(Receipt::read(&open_directory(&root.join("plugins"))?, name)?.is_some())
}

pub(crate) fn managed_names(root: &Path) -> Result<BTreeSet<String>> {
    let _guard = PUBLICATION.lock().unwrap_or_else(|e| e.into_inner());
    Receipt::names(&open_directory(&root.join("plugins"))?)
}

pub(crate) fn offers(root: &Path) -> Result<Vec<Offer>> {
    let _guard = PUBLICATION.lock().unwrap_or_else(|e| e.into_inner());
    let plugins = open_directory(&root.join("plugins"))?;
    let mut names = Receipt::names(&plugins)?;
    match packages::discover(&root.join("packages")) {
        Ok(entries) => names.extend(entries.into_iter().map(|p| p.name)),
        Err(e) if not_found(&e) => (),
        Err(e) => return Err(e),
    }
    let mut offers = Vec::new();
    for name in names {
        match lookup_in(root, &plugins, &name, false) {
            Ok(Some(offer)) => offers.push(offer),
            Ok(None) => (),
            Err(e) if not_found(&e) => (), // A missing pinned origin cannot be replaced by another offer.
            Err(e) => return Err(e),
        }
    }
    Ok(offers)
}

fn installed_slot(root: &Path, name: &str, directory: bool) -> Result<Option<String>> {
    match packages::find(&root.join("plugins"), &format!("legacy:{name}")) {
        Ok(package) => {
            let slot = filename(&package.path)?;
            ensure!(
                package_name(slot, directory)? == name,
                "installed Python package has a conflicting kind"
            );
            Ok(Some(slot.to_owned()))
        }
        Err(e) if e.is::<packages::NotInstalled>() => Ok(None),
        Err(e) => Err(e),
    }
}

/// Only paths named in the installation receipt are opened. In particular a
/// private log created next to or below a distribution file is never read.
pub(crate) fn installed_artifact(root: &Path, name: &str) -> Result<Option<PythonArtifact>> {
    packages::valid_name(name)?;
    let _guard = PUBLICATION.lock().unwrap_or_else(|e| e.into_inner());
    let plugins = open_directory(&root.join("plugins"))?;
    let Some((record, _)) = Receipt::read(&plugins, name)? else {
        return Ok(None);
    };
    let slot = installed_slot(root, name, record.snapshot.directory())?
        .context("managed Python package is missing")?;
    Ok(Some(record.snapshot.verify(&plugins, &slot)?))
}

fn tree(slot: &str, artifact: PythonArtifact, shared: &BTreeSet<String>) -> Tree {
    match artifact {
        PythonArtifact::File(bytes) => BTreeMap::from([(slot.to_owned(), Some(bytes))]),
        PythonArtifact::Directory(members) => std::iter::once((String::new(), None))
            .chain(members)
            .filter(|(path, data)| data.is_some() || !shared.contains(path))
            .map(|(path, data)| {
                (
                    if path.is_empty() {
                        slot.to_owned()
                    } else {
                        format!("{slot}/{path}")
                    },
                    data,
                )
            })
            .collect(),
    }
}

// A rejected first load or a prior uninstall can leave runtime data in the
// plugin directory. Reuse its directories. Every new distribution file needs a vacant name. These pre-existing directories are never removed.
fn existing_directories(
    plugins: &Dir,
    slot: &str,
    snapshot: &Snapshot,
) -> Result<BTreeSet<String>> {
    let mut shared = BTreeSet::new();
    let Snapshot::Directory(members) = snapshot else {
        return Ok(shared);
    };
    match plugins.symlink_metadata(slot) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(shared),
        result => {
            result?;
        }
    }
    let root = open_child(plugins, slot)?;
    for marker in ["plugin.toml", "__init__.py"] {
        match root.symlink_metadata(marker) {
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
            Ok(_) => bail!("another package occupies {slot:?}"),
        }
    }
    shared.insert(String::new());
    for (path, _) in members.iter().filter(|(_, v)| v.is_none()) {
        let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        if shared.contains(parent) {
            let (parent, leaf) = transaction::parent_of(&root, path)?;
            match open_child(&parent, leaf) {
                Ok(_) => {
                    shared.insert(path.clone());
                }
                Err(e) if e.kind() == ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(shared)
}

pub(crate) fn stage(root: &Path, offer: &Offer, update: bool) -> Result<LocalChange> {
    let _guard = PUBLICATION.lock().unwrap_or_else(|e| e.into_inner());
    let plugins = open_directory(&root.join("plugins"))?;
    source_boundary(root, &offer.path)?;
    let source_slot = offer.origin.slot()?;
    ensure!(
        package_name(source_slot, offer.snapshot.directory())? == offer.name,
        "invalid Python offer identity"
    );
    ensure!(
        offer.origin.selects(root, &offer.path)?,
        "offer belongs to another instance package directory"
    );
    let name = &offer.name;
    ensure!(
        !pagermaid_catalog::local_versions(root)?.contains_key(name),
        "a historical catalog already owns {name:?}"
    );
    let prior = Receipt::read(&plugins, name)?;
    let installed = installed_slot(root, name, offer.snapshot.directory())?;
    ensure!(
        prior.is_none() || installed.is_some(),
        "managed Python package is missing"
    );
    ensure!(
        !update || prior.is_some(),
        "no installed local Python distribution owns {name:?}"
    );
    let origin = if let Some((record, _)) = &prior {
        ensure!(
            record.origin.selects(root, &offer.path)?
                && record.snapshot.directory() == offer.snapshot.directory(),
            "refusing to change the installed Python package source"
        );
        record.origin.clone()
    } else {
        // An explicitly selected host path stays pinned even if the instance is
        // later restored elsewhere. Named instance sources stay relative to it.
        offer.origin.clone()
    };
    let slot = installed.as_deref().unwrap_or(source_slot);
    // Even a dangling symlink in the opposite enable/disable slot is a conflict.
    let other = slot
        .strip_suffix(".disabled")
        .map_or_else(|| format!("{slot}.disabled"), str::to_owned);
    if pagermaid_user_commands::is_package_component(&other) {
        match plugins.symlink_metadata(&other) {
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
            Ok(_) => bail!("conflicting Python package destination {other:?}"),
        }
    }
    let artifact = offer.artifact()?;
    let shared = match &prior {
        Some((previous, _)) => previous
            .shared
            .iter()
            .filter(|path| offer.snapshot.has_directory(path))
            .cloned()
            .collect(),
        None if installed.is_none() => existing_directories(&plugins, slot, &offer.snapshot)?,
        None => BTreeSet::new(),
    };
    let record = Receipt {
        name: name.clone(),
        origin,
        snapshot: offer.snapshot.clone(),
        shared,
    };
    let key = Receipt::key(name);
    let mut before = Tree::new();
    if installed.is_some() {
        // A pre-receipt installation may be adopted only by an install whose
        // entire distribution already matches the installed bytes.
        let old = prior.as_ref().map_or(&record, |(r, _)| r);
        before = tree(slot, old.snapshot.verify(&plugins, slot)?, &old.shared);
    }
    if let Some((previous, bytes)) = prior {
        if record == previous {
            return Ok(LocalChange::unchanged());
        }
        before.insert(key.clone(), Some(bytes));
    }
    let mut after = tree(slot, artifact, &record.shared);
    after.insert(key, Some(record.encode()?));
    LocalChange::publish(plugins, &before, &after)
}

/// A Telegram reply takes ownership of an installed file. Leave its bytes in
/// place for the catalog transaction to replace and roll back, and retire only
/// the old source receipt. Never modify the owner's original distribution.
pub(crate) fn stage_detach_file(root: &Path, name: &str) -> Result<Option<LocalChange>> {
    packages::valid_name(name)?;
    let _guard = PUBLICATION.lock().unwrap_or_else(|e| e.into_inner());
    let plugins = open_directory(&root.join("plugins"))?;
    let Some((record, bytes)) = Receipt::read(&plugins, name)? else {
        return Ok(None);
    };
    ensure!(
        !record.snapshot.directory()
            && !pagermaid_catalog::local_versions(root)?.contains_key(name),
        "conflicting Python package or source"
    );
    let slot = installed_slot(root, name, false)?.context("managed Python file is missing")?;
    record.snapshot.verify(&plugins, &slot)?;
    let before = Tree::from([(Receipt::key(name), Some(bytes))]);
    LocalChange::publish(plugins, &before, &Tree::new()).map(Some)
}

pub(crate) fn stage_remove(root: &Path, name: &str) -> Result<Option<LocalChange>> {
    packages::valid_name(name)?;
    let _guard = PUBLICATION.lock().unwrap_or_else(|e| e.into_inner());
    let plugins = open_directory(&root.join("plugins"))?;
    let Some((record, bytes)) = Receipt::read(&plugins, name)? else {
        return Ok(None);
    };
    ensure!(
        !pagermaid_catalog::local_versions(root)?.contains_key(name),
        "conflicting historical Python installation record"
    );
    let slot = installed_slot(root, name, record.snapshot.directory())?
        .context("managed Python package is missing")?;
    let mut before = tree(
        &slot,
        record.snapshot.verify(&plugins, &slot)?,
        &record.shared,
    );
    before.insert(Receipt::key(name), Some(bytes));
    LocalChange::publish(plugins, &before, &Tree::new()).map(Some)
}

#[cfg(test)]
mod tests;
