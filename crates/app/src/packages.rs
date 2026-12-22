use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use anyhow::{bail, ensure, Context, Result};
use serde::Serialize;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Family {
    Native,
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

pub fn discover(directory: &Path) -> Result<Vec<Package>> {
    let mut entries = Vec::new();
    for item in fs::read_dir(directory)? {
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
        let kind = item.file_type()?;
        let (family, name) = if kind.is_dir() && item.path().join("plugin.toml").is_file() {
            (Family::Native, base)
        } else if kind.is_dir() && item.path().join("__init__.py").is_file() {
            (Family::Legacy, base)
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
            path: item.path(),
        });
    }
    entries.sort_by(|a, b| (&a.name, a.family, a.enabled).cmp(&(&b.name, b.family, b.enabled)));
    Ok(entries)
}

fn valid_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && !name.starts_with('.')
            && !name.ends_with(".disabled")
            && !name
                .chars()
                .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':'))
            && matches!(
                Path::new(name).components().collect::<Vec<_>>().as_slice(),
                [Component::Normal(_)]
            ),
        "invalid plugin name {name:?}"
    );
    Ok(())
}

fn filename(name: &str, family: Family, enabled: bool) -> String {
    let ext = if family == Family::Legacy { ".py" } else { "" };
    let disabled = if enabled { "" } else { ".disabled" };
    format!("{name}{ext}{disabled}")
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
    let (family, name) = match selector.split_once(':') {
        Some(("pm", name)) => (Some(Family::Native), name),
        Some(("legacy", name)) => (Some(Family::Legacy), name),
        Some(_) => bail!("select a plugin as pm:NAME or legacy:NAME"),
        None => (None, selector),
    };
    valid_name(name)?;
    let mut matches = discover(directory)?
        .into_iter()
        .filter(|p| p.name == name && family.is_none_or(|f| f == p.family));
    let package = matches
        .next()
        .ok_or_else(|| NotInstalled(selector.to_owned()))?;
    ensure!(matches.next().is_none(), "ambiguous plugin {selector:?}; inspect the enabled and disabled copies and use pm:NAME or legacy:NAME");
    Ok(package)
}

pub struct StateChange {
    original: PathBuf,
    current: PathBuf,
    pending: bool,
}

impl StateChange {
    pub fn stage(directory: &Path, selector: &str, enabled: bool) -> Result<Option<Self>> {
        let package = find(directory, selector)?;
        if enabled == package.enabled {
            return Ok(None);
        }
        let present = package
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .context("invalid installed filename")?;
        let next = if enabled {
            present
                .strip_suffix(".disabled")
                .context("missing disabled filename suffix")?
                .to_owned()
        } else {
            format!("{present}.disabled")
        };
        let dest = directory.join(next);
        ensure!(
            !dest.try_exists()?,
            "destination {} already exists",
            dest.display()
        );
        fs::rename(&package.path, &dest)
            .with_context(|| format!("change state of {}", package.path.display()))?;
        Ok(Some(Self {
            original: package.path,
            current: dest,
            pending: true,
        }))
    }

    pub fn commit(mut self) {
        self.pending = false;
    }
}

impl Drop for StateChange {
    fn drop(&mut self) {
        if self.pending {
            let reverted = self.original.try_exists().and_then(|exists| {
                if exists {
                    Err(std::io::ErrorKind::AlreadyExists.into())
                } else {
                    fs::rename(&self.current, &self.original)
                }
            });
            if let Err(err) = reverted {
                eprintln!("Could not restore {}: {err}", self.original.display());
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
    staging: Option<tempfile::TempDir>,
    original: PathBuf,
}

impl Removal {
    pub fn stage(directory: &Path, selector: &str) -> Result<Self> {
        let package = find(directory, selector)?;
        let staging = tempfile::Builder::new()
            .prefix(".pagermaid-uninstall-")
            .tempdir_in(directory)?;
        fs::rename(&package.path, staging.path().join("package"))?;
        Ok(Self {
            staging: Some(staging),
            original: package.path,
        })
    }

    pub fn rollback(mut self) -> Result<()> {
        self.restore()
    }

    fn restore(&mut self) -> Result<()> {
        let Some(staging) = self.staging.take() else {
            return Ok(());
        };
        let directory = staging.keep();
        let backup = directory.join("package");
        ensure!(
            !self.original.try_exists()?,
            "cannot restore {}; previous package is at {}",
            self.original.display(),
            backup.display()
        );
        fs::rename(&backup, &self.original)
            .with_context(|| format!("restore package from {}", backup.display()))?;
        fs::remove_dir(directory)?;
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

fn available(directory: &Path, name: &str, family: Family) -> Result<()> {
    valid_name(name)?;
    ensure!(
        !discover(directory)?
            .iter()
            .any(|p| p.name == name && p.family == family),
        "plugin {name:?} is already installed"
    );
    for enabled in [true, false] {
        let dest = directory.join(filename(name, family, enabled));
        ensure!(!dest.try_exists()?, "{} already exists", dest.display());
    }
    Ok(())
}

/// Stage a Python package with its relative imports and data files.
pub fn install_python_package(directory: &Path, source: &Path) -> Result<String> {
    let original_name = source
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid package directory")?;
    let name = original_name
        .strip_suffix(".disabled")
        .unwrap_or(original_name);
    available(directory, name, Family::Legacy)?;
    let destination = directory.join(original_name);
    ensure!(
        !destination.try_exists()?,
        "{} already exists",
        destination.display()
    );
    let source = source.canonicalize()?;
    ensure!(
        !directory.canonicalize()?.starts_with(&source),
        "package source contains the installation directory"
    );
    ensure!(
        fs::symlink_metadata(source.join("__init__.py")).is_ok_and(|m| m.is_file()),
        "Python plugin packages need an __init__.py file"
    );
    let staged = tempfile::Builder::new()
        .prefix(".pagermaid-stage-")
        .tempdir_in(directory)?;
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        for entry in fs::read_dir(source.join(&relative))? {
            let entry = entry?;
            if entry.file_name() == "__pycache__" || entry.file_name() == ".git" {
                continue;
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                ensure!(
                    entry.metadata()?.file_attributes() & 0x400 == 0,
                    "package contains a reparse point"
                );
            }
            let child = relative.join(entry.file_name());
            let target = staged.path().join(&child);
            let kind = entry.file_type()?;
            if kind.is_dir() {
                fs::create_dir(&target)?;
                pending.push(child);
            } else if kind.is_file() {
                fs::copy(entry.path(), target)?;
            } else {
                bail!(
                    "package entry {} is not a regular file or directory",
                    child.display()
                );
            }
        }
    }
    fs::rename(staged.path(), destination)?;
    Ok(name.to_owned())
}

/// Install a historical plugin byte for byte. User-managed dependencies stay in the worker environment.
pub fn install_python(directory: &Path, source: &Path) -> Result<String> {
    let file_name = source
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid plugin filename")?;
    let (base, enabled) = file_name
        .strip_suffix(".disabled")
        .map_or((file_name, true), |n| (n, false));
    let name = base
        .strip_suffix(".py")
        .context("expected a .py or .py.disabled plugin")?;
    ensure!(
        !name.ends_with("__init__"),
        "package initializers are not plugin entrypoints"
    );
    available(directory, name, Family::Legacy)?;
    let mut tmp = tempfile::NamedTempFile::new_in(directory)?;
    let mut original = fs::File::open(source)?;
    std::io::copy(&mut original, &mut tmp)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(directory.join(filename(name, Family::Legacy, enabled)))?;
    Ok(name.to_owned())
}

/// Stage a manifest and its referenced component on the destination filesystem before publication.
pub fn install_native(
    directory: &Path,
    source: &Path,
    name: &str,
    component: &Path,
    validate: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    available(directory, name, Family::Native)?;
    ensure!(
        component
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
            && component.file_name().is_some(),
        "component path must be relative to its package"
    );
    let source = source.canonicalize()?;
    let wasm = source
        .join(component)
        .canonicalize()
        .context("locate plugin component")?;
    let manifest = source.join("plugin.toml").canonicalize()?;
    ensure!(
        wasm.starts_with(&source) && manifest.starts_with(&source),
        "plugin files must reside within their package"
    );
    let staged = tempfile::Builder::new()
        .prefix(".pagermaid-stage-")
        .tempdir_in(directory)?;
    fs::copy(&manifest, staged.path().join("plugin.toml"))?;
    let target = staged.path().join(component);
    fs::create_dir_all(target.parent().unwrap())?;
    fs::copy(wasm, target)?;
    validate(staged.path())?;
    let destination = directory.join(name);
    ensure!(
        !destination.try_exists()?,
        "{} already exists",
        destination.display()
    );
    fs::rename(staged.path(), destination)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn python_package_toggles_restore_relative_imports_and_data() {
        let scratch = tempfile::tempdir().unwrap();
        let src = scratch.path().join("library");
        let dest = scratch.path().join("installed");
        fs::create_dir(&src).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(src.join("__init__.py"), b"from .command import hello\n").unwrap();
        fs::write(src.join("command.py"), b"hello = 'world'\n").unwrap();
        fs::write(src.join("local.txt"), b"payload").unwrap();
        assert_eq!(install_python_package(&dest, &src).unwrap(), "library");
        assert_eq!(discover(&dest).unwrap()[0].family, Family::Legacy);
        set_enabled(&dest, "legacy:library", false).unwrap();
        assert!(dest.join("library.disabled/command.py").is_file());
        assert!(!discover(&dest).unwrap()[0].enabled);
        set_enabled(&dest, "legacy:library", true).unwrap();
        assert_eq!(
            fs::read(dest.join("library/local.txt")).unwrap(),
            b"payload"
        );
    }

    #[test]
    fn collision_between_dialects_is_explicit_and_toggles_preserve_contents() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("ping")).unwrap();
        fs::write(dir.path().join("ping/plugin.toml"), b"native").unwrap();
        fs::write(dir.path().join("ping.py"), b"async def ping(): pass").unwrap();
        assert!(set_enabled(dir.path(), "ping", false).is_err());
        set_enabled(dir.path(), "legacy:ping", false).unwrap();
        assert!(dir.path().join("ping/plugin.toml").is_file());
        assert!(dir.path().join("ping.py.disabled").is_file());
        set_enabled(dir.path(), "legacy:ping", true).unwrap();
        assert_eq!(discover(dir.path()).unwrap().len(), 2);
    }

    #[test]
    fn broken_install_leaves_no_active_package_and_existing_files_survive() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("source");
        let dest = root.path().join("dest");
        fs::create_dir(&src).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(src.join("plugin.toml"), b"manifest").unwrap();
        fs::write(src.join("plug.wasm"), b"component").unwrap();
        let rejected = install_native(&dest, &src, "sample", Path::new("plug.wasm"), |_| {
            bail!("invalid component")
        });
        assert!(rejected.is_err());
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
        install_native(&dest, &src, "sample", Path::new("plug.wasm"), |_| Ok(())).unwrap();
        assert!(install_native(&dest, &src, "sample", Path::new("plug.wasm"), |_| Ok(())).is_err());
        assert!(
            install_native(&dest, &src, "../sample", Path::new("plug.wasm"), |_| Ok(())).is_err()
        );
    }
}
