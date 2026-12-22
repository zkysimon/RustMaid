//! Local file operations for the legacy plugin helpers. Relative arguments use the
//! selected instance, independent of an embedded interpreter's current directory.
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io,
    path::{Component, Path, PathBuf},
};

use anyhow::{bail, ensure, Context, Result};
use tempfile::NamedTempFile;

use crate::{
    archive::{self, Tree, MAX_ENTRIES},
    paths::{self, Scope},
    sqlite, transaction,
};

mod migration;
#[cfg(windows)]
#[doc(hidden)]
pub mod windows_security;
mod worker;
pub use migration::rename;
pub use worker::{serve, Operation};

pub(crate) fn private_dir(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    return windows_security::private_dir(path);
    #[cfg(not(windows))]
    paths::private_dir(path)
}

pub(crate) fn private_file(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    return windows_security::private_file(path);
    #[cfg(not(windows))]
    paths::private_file(path)
}

pub(crate) fn pending_file(parent: &Path) -> io::Result<NamedTempFile> {
    tempfile::Builder::new().make_in(parent, private_file)
}

fn name(path: &Path) -> Result<String> {
    path.to_str()
        .map(|p| p.replace(std::path::MAIN_SEPARATOR, "/"))
        .context("non-UTF-8 local path")
}

// Check the original components before normalizing or creating anything. Work
// from the instance's verified directory, including for an absolute spelling
// of the same root (e.g. with/without a Windows verbatim disk prefix).
fn relative(root: &Path, path: &Path) -> Result<String> {
    paths::local_path(path)?;
    ensure!(
        !path.components().any(|c| c == Component::ParentDir),
        "parent traversal in local path"
    );
    let relative = if path.is_absolute() {
        let anchor: PathBuf = path.components().take(root.components().count()).collect();
        ensure!(
            anchor.canonicalize()? == root,
            "path is outside the instance"
        );
        path.strip_prefix(anchor)?
    } else {
        path
    };
    ensure!(
        relative
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
        "expected a local instance path"
    );
    let clean: PathBuf = relative
        .components()
        .filter(|c| *c != Component::CurDir)
        .collect();
    let relative = name(&clean)?;
    Scope::Assets.validate(&relative, false)?;
    paths::inspect(root, &relative)?;
    Ok(relative)
}

pub(crate) fn operation_lock(root: &Path) -> Result<File> {
    let path = root.join(".pagermaid-assets.lock");
    ensure!(
        paths::metadata(&path)?.is_none_or(|meta| meta.is_file()),
        "invalid local operation lock"
    );
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options.open(path)?;
    lock.try_lock()
        .context("a local archive or migration is in progress")?;
    Ok(lock)
}

fn database_companion(root: &Path, name: &str) -> Result<bool> {
    let Some((main, _)) = sqlite::sidecar_of(name) else {
        return Ok(false);
    };
    if main.is_empty() || main.ends_with('/') {
        return Ok(false);
    }
    if sqlite::managed(main) {
        return Ok(true);
    }
    if paths::inspect(root, main)?.is_some_and(|meta| meta.is_file()) {
        return sqlite::database(&root.join(main));
    }
    Ok(false)
}

/// Write exactly the requested files and directories using their basenames as
/// tar roots. Run in a process without other SQLite connections to these files.
pub fn make_tar_gz(instance: &Path, output: &Path, sources: &[PathBuf]) -> Result<()> {
    let root = paths::root(instance)?;
    let _lock = operation_lock(&root)?;
    let local_output = relative(&root, output)?;
    let output = paths::archive_path(&root, &root.join(&local_output))?;
    ensure!(
        !paths::identity(&local_output).ends_with(".SESSION")
            && paths::identity(&local_output) != "INSTALL.LOCK"
            && !database_companion(&root, &local_output)?,
        "the archive would replace instance state"
    );
    let checked_output = if paths::metadata(&output)?.is_some() {
        ensure!(
            !sqlite::database(&output)?,
            "the archive would replace a SQLite database"
        );
        output.canonicalize()?
    } else {
        output.clone()
    };
    let mut roots = BTreeMap::new();
    for source in sources {
        let local = relative(&root, source)?;
        ensure!(
            !paths::live_file(&local),
            "process files cannot be selected"
        );
        let source = root.join(&local);
        let actual = source.canonicalize()?;
        ensure!(
            !checked_output.starts_with(&actual),
            "the archive destination is a selected source"
        );
        let leaf = local.rsplit('/').next().context("missing source name")?;
        ensure!(
            roots.insert(leaf.to_owned(), source).is_none(),
            "duplicate source basename"
        );
        ensure!(roots.len() <= MAX_ENTRIES, "too many archive sources");
    }
    let resolve = |member: &str| -> Result<PathBuf> {
        let (first, rest) = member.split_once('/').unwrap_or((member, ""));
        let top = roots.get(first).context("source root is missing")?;
        Ok(if rest.is_empty() {
            top.clone()
        } else {
            top.join(rest)
        })
    };
    let mut tree = Tree::new(Scope::Assets);
    let mut pending = roots.keys().cloned().collect();
    archive::inventory_roots(&mut tree, &mut pending, resolve, false)?;
    let directory = output.parent().context("missing archive parent")?;
    let scratch = tempfile::tempdir_in(directory)?;
    let snapshots = scratch.path().join("snapshots");
    private_dir(&snapshots)?;
    let images = sqlite::prepare_from(resolve, &mut tree, &snapshots, None)?;
    let mut locations = images.snapshots;
    for name in tree.files.keys() {
        if !locations.contains_key(name) {
            let path = resolve(name)?;
            let actual = self::name(path.strip_prefix(&root)?)?;
            ensure!(
                !sqlite::managed(&actual),
                "invalid managed database: {actual:?}"
            );
            ensure!(
                !database_companion(&root, &actual)?,
                "SQLite companion selected without its main file"
            );
            locations.insert(name.clone(), path);
        }
    }
    let mut pending = pending_file(directory)?;
    archive::write(&root, &tree, &locations, pending.as_file_mut())?;
    pending.as_file().sync_all()?;
    paths::rename(&pending.into_temp_path(), &output)?;
    Ok(())
}

fn reject_instance_directory(dir: &Path) -> Result<()> {
    ensure!(
        paths::metadata(&dir.join(".pagermaid-rust.lock"))?.is_none(),
        "use the offline restore command for another RustMaid instance"
    );
    Ok(())
}

fn check_overlay(dest: &Path, tree: &Tree) -> Result<()> {
    for dir in &tree.dirs {
        if paths::inspect(dest, dir)?.is_some_and(|m| m.is_dir()) {
            reject_instance_directory(&dest.join(dir))?;
        }
    }
    for name in tree.files.keys() {
        let target = dest.join(name);
        if paths::inspect(dest, name)?.is_some_and(|m| m.is_file()) && sqlite::database(&target)? {
            paths::require_single_link(&target)?;
            // An ordinary extraction directory has no application owner lock.
            // Leave active or unrecovered databases and their sidecars together.
            ensure!(
                !migration::has_sidecars(&target)?,
                "close the destination SQLite database before restoring it"
            );
            let db = pagermaid_sqlite::open_with_flags(
                &target,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                    | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?;
            db.busy_timeout(std::time::Duration::ZERO)?;
            db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; ROLLBACK")?;
        }
    }
    Ok(())
}

/// Overlay a caller-owned local directory with its SQLite users stopped.
/// Files absent from the archive are preserved. The running
/// instance owns its data and plugins; full-instance restores use the offline
/// backup API. This helper never translates config.yml or consumes Redis data.
pub fn un_tar_gz(instance: &Path, filename: &Path, destination: &Path) -> Result<()> {
    let root = paths::root(instance)?;
    let relative_dest = relative(&root, destination)?;
    let first = relative_dest
        .split('/')
        .next()
        .context("missing destination")?;
    ensure!(
        !matches!(paths::identity(first).as_str(), "DATA" | "PLUGINS"),
        "restore live instance data and plugins with the offline restore command"
    );
    let dest = root.join(&relative_dest);
    let archive = root.join(relative(&root, filename)?);
    ensure!(
        !archive.starts_with(&dest),
        "input archive is inside the restore directory"
    );
    let _lock = operation_lock(&root)?;
    let input = File::open(archive)?;
    let mut parent = root.clone();
    for component in relative_dest.split('/') {
        parent.push(component);
        if paths::metadata(&parent)?.is_none() {
            break;
        }
        reject_instance_directory(&parent)?;
    }
    create_dirs(&root, &relative_dest)?;
    transaction::recover_for(&dest, Scope::Assets)?;
    transaction::staged_for(&dest, Scope::Assets, |work| {
        let payload = work.join("payload");
        let mut tree = archive::extract_for(input, &payload, Scope::Assets)?;
        check_overlay(&dest, &tree)?;
        let images = sqlite::prepare(&payload, &mut tree, &work.join("snapshots"), Some(&dest))?;
        let plan = transaction::Plan::build(&dest, &tree, &images)?;
        plan.publish(work)?;
        plan.apply(&dest, work, &tree, &images)?;
        transaction::commit(work)
    })
}

fn create_dirs(root: &Path, relative: &str) -> Result<()> {
    let mut dir = root.to_owned();
    for component in relative.split('/') {
        let parent = dir.clone();
        dir.push(component);
        match paths::metadata(&dir)? {
            Some(m) => ensure!(m.is_dir(), "expected an ordinary destination directory"),
            None => {
                private_dir(&dir)?;
                paths::sync_dir(&parent)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
