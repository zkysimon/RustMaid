//! Local gzip/tar backups of one explicitly selected RustMaid instance.
//!
//! The caller must hold the instance's exclusive lock and keep the account,
//! plugins and other database owners stopped for the duration of each call.
//! On startup call [recover] after acquiring that lock and before initializing
//! configuration, databases or plugins. No account client is opened here.
//!
//! Archive paths are explicit local files, relative to the caller's working
//! directory when not absolute. Keep the archive outside the managed trees;
//! an archive beside the instance's data and plugins directories is supported.
//!
//! The gzip/tar reader accepts regular files, directories and hard links to
//! regular files in the same archive. Symbolic links, special files and
//! ambiguous portable names are rejected. Limits are 100,000 paths and
//! 64 GiB of unpacked file data.

mod archive;
pub mod command;
mod import;
pub mod legacy;
mod paths;
mod sqlite;
mod transaction;

use std::{
    fs::{self, File},
    path::Path,
};

use anyhow::{Context, Result};
use tempfile::NamedTempFile;

pub use import::import_pagermaid;

/// Write data/, plugins/ and the historical root config.yml when present.
/// Regular files (including local Redis export files) are opaque except for
/// SQLite images. The new archive replaces its destination only after flush.
pub fn create(root: &Path, archive: &Path) -> Result<()> {
    let root = paths::root(root)?;
    transaction::recover(&root)?;
    let output = paths::archive_path(&root, archive)?;
    transaction::staged(&root, |work| {
        let mut tree = archive::inventory(&root)?;
        let images = sqlite::prepare(&root, &mut tree, &work.join("snapshots"), None)?;
        let mut temp = NamedTempFile::new_in(output.parent().context("missing output directory")?)?;
        archive::write(&root, &tree, &images.snapshots, temp.as_file_mut())?;
        temp.as_file().sync_all()?;
        paths::rename(&temp.into_temp_path(), &output)?;
        Ok(())
    })
}

/// Validate, stage and overlay an archive. Files absent from it are preserved,
/// except for the stale sidecars of restored SQLite databases. Uncommitted
/// changes are rolled back before an error is returned, or by [recover] if
/// an interruption or filesystem error prevents immediate rollback.
pub fn restore(root: &Path, archive: &Path) -> Result<()> {
    let root = paths::root(root)?;
    transaction::recover(&root)?;
    let input = File::open(paths::archive_path(&root, archive)?).context("open backup archive")?;
    restore_from(&root, |payload| archive::extract(input, payload))
}

fn restore_from(root: &Path, extract: impl FnOnce(&Path) -> Result<archive::Tree>) -> Result<()> {
    restore_checked(root, paths::Scope::Instance, extract, || Ok(()))
}

fn restore_checked(
    root: &Path,
    scope: paths::Scope,
    extract: impl FnOnce(&Path) -> Result<archive::Tree>,
    before_publish: impl FnOnce() -> Result<()>,
) -> Result<()> {
    transaction::staged_for(root, scope, |work| {
        let payload = work.join("payload");
        let mut tree = extract(&payload)?;
        tree.scope = scope;
        // Old releases looked up config.yml in the instance root. Restore it
        // there too, but make it effective on new installations.
        if let Some(attrs) = tree.files.get("config.yml").copied() {
            if !tree.files.contains_key("data/config.yml") {
                tree.add("data/config.yml", Some(attrs))?;
                fs::create_dir_all(payload.join("data"))?;
                std::io::copy(
                    &mut File::open(payload.join("config.yml"))?,
                    &mut paths::private_file(&payload.join("data/config.yml"))?,
                )?;
            }
        }
        let images = sqlite::prepare(&payload, &mut tree, &work.join("snapshots"), Some(root))?;
        let plan = transaction::Plan::build(root, &tree, &images)?;
        before_publish()?;
        plan.publish(work)?;
        plan.apply(root, work, &tree, &images)?;
        transaction::commit(work)
    })
}

/// Roll back any interrupted restore, or finish cleaning up a committed one.
/// This is idempotent and does not require the original archive. A recovery
/// error must stop instance startup so a later retry can finish safely.
pub fn recover(root: &Path) -> Result<()> {
    transaction::recover(&paths::root(root)?)
}

#[cfg(test)]
mod tests;
