use std::{
    io::Read,
    path::{Component, Path, PathBuf},
};

use anyhow::{bail, ensure, Context, Result};
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};
use serde::Serialize;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Family {
    Legacy,
}

#[derive(Debug, Serialize)]
pub struct Package {
    pub name: String,
    pub family: Family,
    pub enabled: bool,
    #[serde(skip)]
    pub path: PathBuf,
}

#[cfg(windows)]
fn reject_reparse(meta: &cap_std::fs::Metadata) -> std::io::Result<()> {
    use cap_std::fs::MetadataExt;
    if meta.file_attributes() & 0x400 != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "unexpected package reparse point",
        ));
    }
    Ok(())
}

pub(crate) fn open_child(directory: &Dir, name: impl AsRef<Path>) -> std::io::Result<Dir> {
    let name = name.as_ref();
    #[cfg(windows)]
    reject_reparse(&directory.symlink_metadata(name)?)?;
    let child = directory.open_dir_nofollow(name)?;
    #[cfg(windows)]
    reject_reparse(&child.dir_metadata()?)?;
    Ok(child)
}

/// Start at the filesystem root and open each path component without following
/// links. In particular a saved CLI path cannot be redirected by replacing a
/// parent with a junction/symlink between installation and a later chat update.
pub(crate) fn open_directory(path: &Path) -> Result<Dir> {
    let path = std::path::absolute(path)?;
    #[cfg(windows)]
    if let Some(Component::Prefix(prefix)) = path.components().next() {
        use std::path::Prefix;
        ensure!(
            matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)),
            "expected a local disk directory"
        );
    }
    let base = path.ancestors().last().context("missing filesystem root")?;
    let mut dir = Dir::open_ambient_dir(base, ambient_authority())?;
    for component in path.strip_prefix(base)?.components() {
        dir = match component {
            Component::Normal(name) => open_child(&dir, name)
                .with_context(|| format!("open package directory {}", path.display()))?,
            Component::ParentDir => dir.open_parent_dir(ambient_authority())?,
            Component::CurDir => continue,
            _ => bail!("invalid package directory {}", path.display()),
        };
    }
    Ok(dir)
}

pub(crate) fn inspect_file(dir: &Dir, name: &str, limit: usize) -> Result<cap_std::fs::File> {
    ensure!(
        pagermaid_user_commands::is_package_component(name),
        "expected a direct package filename"
    );
    // Inspect before opening: opening a FIFO could block. The open itself is
    // relative to the approved directory and refuses symlinks.
    let entry = dir.symlink_metadata(name)?;
    #[cfg(windows)]
    reject_reparse(&entry)?;
    ensure!(entry.is_file(), "{name} must be a regular file");
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let file = dir.open_with(name, &options)?;
    let meta = file.metadata()?;
    #[cfg(windows)]
    reject_reparse(&meta)?;
    ensure!(
        meta.is_file() && meta.nlink() == 1,
        "refusing linked or special file {name}"
    );
    ensure!(
        meta.len() <= limit as u64,
        "{name} exceeds the package size limit"
    );
    Ok(file)
}

pub(crate) fn read_file(dir: &Dir, name: &str, limit: usize) -> Result<Vec<u8>> {
    let file = inspect_file(dir, name, limit)?;
    let mut bytes = Vec::new();
    file.take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= limit,
        "{name} exceeds the package size limit"
    );
    Ok(bytes)
}

pub fn discover(directory: &Path) -> Result<Vec<Package>> {
    inventory(&open_directory(directory)?, directory, None)
}

fn inventory(dir: &Dir, directory: &Path, selected: Option<&str>) -> Result<Vec<Package>> {
    let mut entries = Vec::new();
    for item in dir.entries()? {
        let item = item?;
        let name = item.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let (base, enabled) = match name.strip_suffix(".disabled") {
            Some(base) => (base, false),
            None => (name, true),
        };
        // Exact lookups still enumerate physical names (case/8.3 aliases
        // must not claim a different package). Avoid stat/opening unrelated
        // directories and manifests, which is expensive on mounted plugin stores.
        if selected.is_some_and(|name| base != name && base.strip_suffix(".py") != Some(name)) {
            continue;
        }
        let kind = item.file_type()?;
        let path = directory.join(name);
        let (family, name) = if kind.is_dir() {
            let Ok(child) = open_child(dir, name) else {
                continue;
            };
            // Never reinterpret an old component directory as Python, even if it
            // contains an unrelated __init__.py. Its files and user state stay untouched.
            if child
                .symlink_metadata("plugin.toml")
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                && child
                    .symlink_metadata("__init__.py")
                    .is_ok_and(|m| m.is_file())
            {
                (Family::Legacy, base)
            } else {
                continue;
            }
        } else if kind.is_file() {
            let Some(stem) = base.strip_suffix(".py") else {
                continue;
            };
            if stem.ends_with("__init__") || stem.is_empty() {
                continue;
            }
            (Family::Legacy, stem)
        } else {
            continue;
        };
        entries.push(Package {
            name: name.to_owned(),
            family,
            enabled,
            path,
        });
    }
    entries.sort_by(|a, b| (&a.name, a.family, a.enabled).cmp(&(&b.name, b.family, b.enabled)));
    Ok(entries)
}

pub(crate) fn valid_name(name: &str) -> Result<()> {
    ensure!(
        pagermaid_user_commands::is_package_component(name)
            && !name.starts_with('.')
            && !name.ends_with(".disabled"),
        "invalid plugin name {name:?}"
    );
    Ok(())
}

#[derive(Debug)]
pub struct NotInstalled(pub String);

impl std::fmt::Display for NotInstalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "plugin {:?} is not installed", self.0)
    }
}
impl std::error::Error for NotInstalled {}

pub(crate) fn find(directory: &Path, selector: &str) -> Result<Package> {
    find_in(&open_directory(directory)?, directory, selector)
}

fn find_in(dir: &Dir, directory: &Path, selector: &str) -> Result<Package> {
    let (family, name) = match selector.split_once(':') {
        Some(("legacy", name)) => (Some(Family::Legacy), name),
        Some(_) => bail!("invalid plugin selector {selector:?}"),
        None => (None, selector),
    };
    valid_name(name)?;
    let mut matches = inventory(dir, directory, Some(name))?
        .into_iter()
        .filter(|p| p.name == name && family.is_none_or(|f| f == p.family));
    let package = matches
        .next()
        .ok_or_else(|| NotInstalled(selector.to_owned()))?;
    // Reject ambiguous active/disabled or file/directory copies of the Python package.
    ensure!(
        !matches.any(|other| other.family == package.family),
        "multiple installed copies of {selector:?}; inspect the plugin files"
    );
    Ok(package)
}

fn vacant(directory: &Dir, name: &str) -> Result<()> {
    match directory.symlink_metadata(name) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
        Ok(_) => bail!("destination {name:?} already exists"),
    }
}

fn installed_filename(package: &Package) -> Result<&str> {
    package
        .path
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid installed filename")
}

fn entry_identity(dir: &Dir, name: &str) -> Result<(u64, u64)> {
    let meta = if dir.symlink_metadata(name)?.is_dir() {
        open_child(dir, name)?.dir_metadata()?
    } else {
        inspect_file(dir, name, usize::MAX)?.metadata()?
    };
    Ok((meta.dev(), meta.ino()))
}

pub struct StateChange {
    directory: Dir,
    identity: (u64, u64),
    original: String,
    current: String,
    pending: bool,
}

impl StateChange {
    pub fn stage(directory: &Path, selector: &str, enabled: bool) -> Result<Option<Self>> {
        let dir = open_directory(directory)?;
        let package = find_in(&dir, directory, selector)?;
        if enabled == package.enabled {
            return Ok(None);
        }
        let original = installed_filename(&package)?.to_owned();
        let current = if enabled {
            original
                .strip_suffix(".disabled")
                .context("missing disabled filename suffix")?
                .to_owned()
        } else {
            format!("{original}.disabled")
        };
        let identity = entry_identity(&dir, &original)?;
        vacant(&dir, &current)?;
        dir.rename(&original, &dir, &current)
            .with_context(|| format!("change state of {original:?}"))?;
        Ok(Some(Self {
            directory: dir,
            identity,
            original,
            current,
            pending: true,
        }))
    }

    pub fn commit(mut self) {
        self.pending = false;
    }

    pub fn rollback(mut self) -> Result<()> {
        let restored = vacant(&self.directory, &self.original).and_then(|()| {
            ensure!(
                entry_identity(&self.directory, &self.current)? == self.identity,
                "plugin was replaced before rollback"
            );
            Ok(self
                .directory
                .rename(&self.current, &self.directory, &self.original)?)
        });
        self.pending = false;
        restored
    }
}

impl Drop for StateChange {
    fn drop(&mut self) {
        if self.pending {
            let restored = vacant(&self.directory, &self.original).and_then(|()| {
                ensure!(
                    entry_identity(&self.directory, &self.current)? == self.identity,
                    "plugin was replaced before rollback"
                );
                Ok(self
                    .directory
                    .rename(&self.current, &self.directory, &self.original)?)
            });
            if let Err(error) = restored {
                eprintln!("Could not restore {:?}: {error:#}", self.original);
            }
        }
    }
}

pub fn set_enabled(directory: &Path, selector: &str, enabled: bool) -> Result<bool> {
    if let Some(change) = StateChange::stage(directory, selector, enabled)? {
        change.commit();
        return Ok(true);
    }
    Ok(false)
}

/// A removed package stays recoverable until the caller has activated the new registry.
pub struct Removal {
    directory: Dir,
    staging: Option<cap_tempfile::TempDir>,
    original: String,
}

impl Removal {
    pub fn stage(directory: &Path, selector: &str) -> Result<Self> {
        let dir = open_directory(directory)?;
        let package = find_in(&dir, directory, selector)?;
        let original = installed_filename(&package)?.to_owned();
        let staging = cap_tempfile::TempDir::new_in(&dir)?;
        dir.rename(&original, &staging, "package")?;
        Ok(Self {
            directory: dir,
            staging: Some(staging),
            original,
        })
    }

    pub fn rollback(mut self) -> Result<()> {
        self.restore()
    }

    fn restore(&mut self) -> Result<()> {
        let Some(staging) = self.staging.take() else {
            return Ok(());
        };
        let result = vacant(&self.directory, &self.original)
            .and_then(|()| Ok(staging.rename("package", &self.directory, &self.original)?));
        if let Err(error) = result {
            staging.into_dir()?;
            return Err(error)
                .context("previous package retained in the plugins staging directory");
        }
        staging.close()?;
        Ok(())
    }

    pub fn commit(mut self) -> Result<()> {
        if let Some(staging) = self.staging.take() {
            staging.close().context("clean up the uninstalled plugin")?;
        }
        Ok(())
    }
}

impl Drop for Removal {
    fn drop(&mut self) {
        if let Err(err) = self.restore() {
            eprintln!("Plugin removal rollback: {err:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn python_package_toggles_restore_relative_imports_and_data() {
        let scratch = tempfile::tempdir().unwrap();
        let dest = scratch.path();
        let src = dest.join("library");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("__init__.py"), b"from .command import hello\n").unwrap();
        fs::write(src.join("command.py"), b"hello = 'world'\n").unwrap();
        fs::write(src.join("local.txt"), b"payload").unwrap();
        assert_eq!(discover(dest).unwrap()[0].family, Family::Legacy);
        set_enabled(dest, "legacy:library", false).unwrap();
        assert!(dest.join("library.disabled/command.py").is_file());
        assert!(!discover(dest).unwrap()[0].enabled);
        set_enabled(dest, "legacy:library", true).unwrap();
        assert_eq!(
            fs::read(dest.join("library/local.txt")).unwrap(),
            b"payload"
        );
    }

    #[test]
    fn retired_directory_never_shadows_or_changes_with_same_name_python() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::create_dir(root.join("ping"))?;
        fs::write(root.join("ping/plugin.toml"), "old")?;
        fs::write(root.join("ping/__init__.py"), "# not a Python package")?;
        fs::write(root.join("ping.py"), "# actual Python")?;
        assert_eq!(find(root, "ping")?.path, root.join("ping.py"));
        assert!(set_enabled(root, "ping", false)?);
        Removal::stage(root, "ping")?.commit()?;
        assert!(discover(root)?.is_empty());
        assert_eq!(fs::read(root.join("ping/plugin.toml"))?, b"old");
        assert_eq!(
            fs::read(root.join("ping/__init__.py"))?,
            b"# not a Python package"
        );
        Ok(())
    }

    #[test]
    fn conflicting_active_and_disabled_copies_are_never_overwritten() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for file in ["ping.py", "ping.py.disabled"] {
            fs::write(dir.path().join(file), file)?;
        }
        assert!(find(dir.path(), "ping").is_err());
        assert!(StateChange::stage(dir.path(), "ping", false).is_err());
        assert!(Removal::stage(dir.path(), "ping").is_err());
        assert_eq!(fs::read_dir(dir.path())?.count(), 2);
        Ok(())
    }

    #[test]
    fn cancelled_toggle_does_not_enable_a_replacement_file() -> Result<()> {
        let root = tempfile::tempdir()?;
        let plugins = root.path();
        fs::write(plugins.join("ping.py"), b"old")?;
        let change = StateChange::stage(plugins, "ping", false)?;
        fs::rename(plugins.join("ping.py.disabled"), plugins.join("saved"))?;
        fs::write(plugins.join("ping.py.disabled"), b"replacement")?;
        drop(change);
        assert!(!plugins.join("ping.py").exists());
        assert_eq!(fs::read(plugins.join("ping.py.disabled"))?, b"replacement");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn state_and_removal_cannot_write_through_a_linked_parent_or_destination() -> Result<()> {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir()?;
        let external = tempfile::tempdir()?;
        fs::write(external.path().join("ping.py"), b"user file")?;
        let plugins = root.path().join("plugins");
        symlink(external.path(), &plugins)?;
        assert!(StateChange::stage(&plugins, "ping", false).is_err());
        assert!(Removal::stage(&plugins, "ping").is_err());
        assert_eq!(fs::read(external.path().join("ping.py"))?, b"user file");
        fs::remove_file(&plugins)?;
        fs::create_dir(&plugins)?;
        fs::write(plugins.join("ping.py"), b"managed")?;
        symlink("missing", plugins.join("ping.py.disabled"))?;
        assert!(StateChange::stage(&plugins, "ping", false).is_err());
        assert_eq!(fs::read(plugins.join("ping.py"))?, b"managed");
        assert_eq!(
            fs::read_link(plugins.join("ping.py.disabled"))?,
            Path::new("missing")
        );
        Ok(())
    }
    #[test]
    #[cfg(unix)]
    fn selected_find_matches_full_inventory_on_name_and_family_boundaries() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let dir = scratch.path();
        for name in [
            "p.py",
            "p.py.py",
            "P.py",
            "other.py",
            "unrelated.py.disabled",
        ] {
            fs::write(dir.join(name), b"# fixture")?;
        }
        fs::create_dir(dir.join("p"))?;
        fs::write(dir.join("p/plugin.toml"), b"# fixture")?;
        fs::create_dir(dir.join("p.py.disabled"))?;
        fs::write(dir.join("p.py.disabled/__init__.py"), b"# fixture")?;
        for (selector, name, family) in [
            ("p", "p", None),
            ("legacy:p", "p", Some(Family::Legacy)),
            ("P", "P", None),
        ] {
            let full = discover(dir)?
                .into_iter()
                .find(|p| p.name == name && family.is_none_or(|f| f == p.family))
                .unwrap();
            let exact = find(dir, selector)?;
            assert_eq!(
                (exact.path, exact.family, exact.enabled),
                (full.path, full.family, full.enabled)
            );
        }
        // p.py directory and p.py.py file are two distinct installed copies of
        // the same legacy package; optimized lookup must keep ambiguity refusal.
        assert!(find(dir, "legacy:p.py").is_err());
        Ok(())
    }

    #[test]
    #[ignore = "offline same-fixture lookup benchmark"]
    fn exact_lookup_inventory_benchmark() -> Result<()> {
        use std::time::Instant;
        let root = tempfile::tempdir()?;
        let directory = root.path();
        for i in 0..28 {
            let dir = directory.join(format!("peer{i}.disabled"));
            fs::create_dir(&dir)?;
            fs::write(dir.join("__init__.py"), b"# dormant")?;
        }
        fs::write(directory.join("selected.py"), b"# selected")?;
        let directory_handle = open_directory(directory)?;
        let mut old = Vec::new();
        let mut new = Vec::new();
        for n in 0..101 {
            for baseline in if n % 2 == 0 {
                [true, false]
            } else {
                [false, true]
            } {
                let start = Instant::now();
                let result = if baseline {
                    inventory(&directory_handle, directory, None)?
                        .into_iter()
                        .find(|p| p.name == "selected")
                        .unwrap()
                } else {
                    find_in(&directory_handle, directory, "selected")?
                };
                assert_eq!(result.name, "selected");
                if baseline {
                    old.push(start.elapsed());
                } else {
                    new.push(start.elapsed());
                }
            }
        }
        old.sort();
        new.sort();
        println!("same fixture n=101: full inventory {:?}, selected {:?}; unrelated directory opens 28->0, file type queries 29->1, names still enumerated",old[50],new[50]);
        Ok(())
    }
}
