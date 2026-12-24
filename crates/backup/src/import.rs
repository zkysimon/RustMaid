//! Offline directory import. Only the private copy is ever passed to SQLite.

use std::{
    collections::BTreeMap,
    fs::{self, File, FileTimes, Metadata},
    io::{self, Read},
    path::Path,
    time::SystemTime,
};

use anyhow::{ensure, Context, Result};

use crate::{
    archive::{self, Attributes, Tree},
    command, paths, restore_checked, sqlite,
};

#[cfg(target_os = "linux")]
mod mounts;

const CONFIG: &str = "data/config.yml";
const LOCKS: &[&str] = &[
    ".pagermaid-rust.lock",
    ".pagermaid-assets.lock",
    "data/.pagermaid-session.lock",
    "data/pagermaid-rust.lock",
];

#[derive(PartialEq, Eq)]
struct Stamp {
    directory: bool,
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    id: (u64, u64),
    #[cfg(unix)]
    changed: (i64, i64),
    #[cfg(windows)]
    created: u64,
}

impl Stamp {
    fn read(meta: &Metadata) -> Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(windows)]
        use std::os::windows::fs::MetadataExt;
        Ok(Self {
            directory: meta.is_dir(),
            len: meta.len(),
            modified: meta.modified()?,
            #[cfg(unix)]
            id: (meta.dev(), meta.ino()),
            #[cfg(unix)]
            changed: (meta.ctime(), meta.ctime_nsec()),
            #[cfg(windows)]
            created: meta.creation_time(),
        })
    }
}

fn destination(root: &Path) -> Result<BTreeMap<&'static str, Stamp>> {
    ensure!(
        paths::metadata(&root.join("config.yml"))?.is_none(),
        "destination already contains config.yml"
    );
    let mut dirs = BTreeMap::new();
    for name in ["data", "plugins"] {
        let path = root.join(name);
        if let Some(meta) = paths::metadata(&path)? {
            ensure!(
                meta.is_dir() && fs::read_dir(path)?.next().is_none(),
                "destination {name}/ must be absent or empty"
            );
            dirs.insert(name, Stamp::read(&meta)?);
        }
    }
    Ok(dirs)
}

struct Source<'a> {
    root: &'a Path,
    // Watch directories too: a newly created WAL changes its parent, not
    // necessarily the main database. Include the root before enumeration.
    entries: BTreeMap<String, Stamp>,
    relocated: BTreeMap<String, String>,
    locks: Vec<File>,
}

impl<'a> Source<'a> {
    fn open(root: &'a Path) -> Result<Self> {
        command::require_clean(root)?;
        let mut source = Self {
            root,
            entries: BTreeMap::new(),
            relocated: BTreeMap::new(),
            locks: Vec::new(),
        };
        source.record("")?;
        // A Python installation need not have any of these. Never create
        // lock files or request write access on a read-only bind mount.
        for &name in LOCKS {
            if let Some(meta) = source.record(name)? {
                ensure!(meta.is_file(), "invalid source lock: {name:?}");
                let file = File::open(root.join(name))?;
                file.try_lock_shared()
                    .context("stop the source instance before importing")?;
                source.locks.push(file);
            }
        }
        Ok(source)
    }

    fn inspect(&self, name: &str) -> Result<Option<Metadata>> {
        if name.is_empty() {
            paths::metadata(self.root)
        } else {
            paths::inspect(self.root, name)
        }
    }

    fn record(&mut self, name: &str) -> Result<Option<Metadata>> {
        let meta = self.inspect(name)?;
        if let Some(meta) = &meta {
            if meta.is_file() {
                paths::require_single_link(&self.root.join(name))?;
            }
            self.entries
                .entry(name.to_owned())
                .or_insert(Stamp::read(meta)?);
        }
        Ok(meta)
    }

    fn check(&self) -> Result<()> {
        for (name, before) in &self.entries {
            let now = self
                .inspect(name)?
                .context("migration source disappeared")?;
            ensure!(
                Stamp::read(&now)? == *before,
                "migration source changed: {name:?}"
            );
        }
        Ok(())
    }

    fn inventory(&mut self, include_plugins: bool) -> Result<Tree> {
        let mut tree = Tree::default();
        let mut roots = vec!["data".to_owned()];
        if include_plugins {
            roots.push("plugins".to_owned());
        }
        archive::inventory_roots(
            &mut tree,
            &mut roots,
            |name| {
                self.record(name)?;
                Ok(self.root.join(name))
            },
            true,
        )?;

        // Pre-1.4.2 installations kept individual files beside the code.
        // Never recurse through the application root or import its environment.
        for entry in fs::read_dir(self.root)? {
            let Ok(leaf) = entry?.file_name().into_string() else {
                continue;
            };
            let name = format!("data/{leaf}");
            let main = sqlite::sidecar_of(&name).map_or(name.as_str(), |(main, _)| main);
            if !sqlite::managed(main)
                && !matches!(
                    leaf.as_str(),
                    "config.yml" | "alias.json" | "gm_policy.csv" | "install.lock"
                )
            {
                continue;
            }
            let meta = self.record(&leaf)?.context("missing migration input")?;
            ensure!(meta.is_file(), "expected a regular file: {leaf:?}");
            if name == CONFIG && tree.files.contains_key(CONFIG) {
                continue;
            }
            tree.add(&name, Some(Attributes::from_metadata(&meta)))?;
            self.relocated.insert(name, leaf);
        }
        ensure!(
            tree.files.contains_key(CONFIG),
            "missing PagerMaid config.yml"
        );
        for name in tree.files.keys().chain(&tree.dirs) {
            if let Some((main, suffix)) = sqlite::sidecar_of(name) {
                if sqlite::managed(main) {
                    ensure!(
                        name.ends_with(suffix)
                            && tree.files.contains_key(name)
                            && tree.files.contains_key(main)
                            && self.relocated.contains_key(name)
                                == self.relocated.contains_key(main),
                        "orphaned or conflicting SQLite companion: {name:?}"
                    );
                }
            }
        }
        Ok(tree)
    }

    fn stage(&self, tree: &Tree, payload: &Path) -> Result<()> {
        let selected = |name: &str| {
            !name
                .split('/')
                .any(|part| part.eq_ignore_ascii_case(".env"))
        };
        for dir in tree.dirs.iter().filter(|d| selected(d)) {
            paths::private_dir(&payload.join(dir))?;
        }
        let mut remaining = archive::MAX_BYTES;
        for name in tree.files.keys().filter(|n| selected(n)) {
            let original = self.relocated.get(name).unwrap_or(name);
            let stamp = self
                .entries
                .get(original)
                .context("missing migration input")?;
            let meta = self.inspect(original)?.context("missing migration input")?;
            ensure!(
                meta.is_file() && Stamp::read(&meta)? == *stamp,
                "source changed: {original:?}"
            );
            ensure!(
                stamp.len <= remaining,
                "migration exceeds the unpacked size limit"
            );
            remaining -= stamp.len;
            let file = File::open(self.root.join(original))?;
            ensure!(
                Stamp::read(&file.metadata()?)? == *stamp,
                "source changed: {original:?}"
            );
            let mut output = paths::private_file(&payload.join(name))?;
            ensure!(
                io::copy(&mut file.take(stamp.len + 1), &mut output)? == stamp.len,
                "source changed during copy: {original:?}"
            );
            output.set_times(FileTimes::new().set_modified(stamp.modified))?;
        }
        for name in tree.files.keys().filter(|n| sqlite::managed(n)) {
            // The callback may read these sessions before the normal restore
            // pass checks the full inventory. Do not discard a database
            // masquerading as a transient index during that first cleanup.
            let shm = format!("{name}-shm");
            if tree.files.contains_key(&shm) {
                ensure!(
                    !sqlite::database(&payload.join(&shm))?,
                    "invalid SQLite sidecar: {shm:?}"
                );
            }
            sqlite::clean_staged(|path| Ok(payload.join(path)), tree, name)?;
        }
        Ok(())
    }
}

/// Import a stopped PagerMaid installation into a locked, uninitialized
/// instance. The caller must run [crate::recover] before importing. Source
/// files are read only. The callback may update data/config.yml and convert
/// sessions in the private instance root, and must close all database handles
/// before returning. Neither the importer nor the callback may run plugins.
pub fn import_pagermaid(
    root: &Path,
    source: &Path,
    include_plugins: bool,
    validate: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let root = paths::root(root)?;
    let source = paths::root(source)?;
    ensure!(
        !root.starts_with(&source) && !source.starts_with(&root),
        "source and destination must be separate, non-nested directories"
    );
    command::require_clean(&root)?;
    let dirs = destination(&root)?;
    #[cfg(target_os = "linux")]
    mounts::check(&root, &source)?;
    let mut inputs = Source::open(&source)?;
    let tree = inputs.inventory(include_plugins)?;
    #[cfg(unix)]
    {
        // canonicalize does not collapse Docker bind mounts. In particular,
        // an empty destination plugin mount may still be part of the source.
        let root_id = Stamp::read(&fs::metadata(&root)?)?.id;
        if let (Some(data), Some(plugins)) = (dirs.get("data"), dirs.get("plugins")) {
            ensure!(
                data.id != plugins.id,
                "destination data and plugins share a mount directory"
            );
        }
        for stamp in inputs.entries.values().filter(|s| s.directory) {
            ensure!(
                stamp.id != root_id && dirs.values().all(|dir| dir.id != stamp.id),
                "destination aliases the source through a mount"
            );
        }
    }
    restore_checked(
        &root,
        paths::Scope::Import,
        |payload| {
            inputs.stage(&tree, payload)?;
            validate(payload)?;
            let mut staged = archive::inventory(payload)?;
            ensure!(
                staged.files.contains_key(CONFIG) && !staged.files.contains_key("config.yml"),
                "expected only data/config.yml after migration"
            );
            for (name, attrs) in &mut staged.files {
                paths::require_single_link(&payload.join(name))?;
                // New owner must be able to update read-only source copies.
                attrs.mode = 0o600;
                if name != CONFIG && !sqlite::managed(name) {
                    attrs.mode |= tree.files.get(name).map_or(0, |a| a.mode & 0o100);
                }
            }
            Ok(staged)
        },
        || {
            inputs.check()?;
            ensure!(destination(&root)? == dirs, "migration destination changed");
            Ok(())
        },
    )
}

#[cfg(test)]
mod tests;
