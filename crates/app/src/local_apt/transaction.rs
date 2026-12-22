//! A journal of changed distribution members. Files moved to private staging
//! keep their original permissions and bytes until activation accepts the change.
//! Untracked children are never traversed, copied, or recursively removed.
use super::{receipt::digest, PUBLICATION};
use crate::packages::{open_child, read_file};
use anyhow::{bail, ensure, Context, Result};
use cap_fs_ext::MetadataExt;
use cap_std::fs::{Dir, OpenOptions, Permissions};
use cap_tempfile::TempDir;
use std::{
    collections::BTreeMap,
    io::{ErrorKind, Write},
};

pub(super) type Tree = BTreeMap<String, Option<Vec<u8>>>;

pub(super) fn parent_of<'a>(root: &Dir, path: &'a str) -> Result<(Dir, &'a str)> {
    let mut dir = root.try_clone()?;
    let mut parts = path.split('/');
    let leaf = parts.next_back().context("missing member name")?;
    for part in parts {
        dir = open_child(&dir, part)?;
    }
    Ok((dir, leaf))
}

#[derive(Debug)]
enum Undo {
    ReturnFile {
        saved: String,
        expected: Option<(usize, String)>,
    },
    DeleteFile {
        len: usize,
        hash: String,
    },
    ReturnDirectory(Permissions),
    DeleteDirectory((u64, u64)),
}

#[derive(Debug)]
struct Publication {
    plugins: Dir,
    work: TempDir,
    undo: Vec<(String, Undo)>,
}

fn remove_empty(dir: &Dir, name: &str) -> Result<bool> {
    match dir.remove_dir(name) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => Ok(false),
        Err(e) => Err(e.into()),
    }
}

impl Publication {
    fn apply(&mut self, before: &Tree, after: &Tree) -> Result<()> {
        let mut modes = BTreeMap::new();
        // Child paths sort after their parents. An old directory containing
        // operator files stays in place when its distribution members go away.
        for (path, data) in before
            .iter()
            .rev()
            .filter(|(p, v)| after.get(*p) != Some(*v))
        {
            let (dir, name) = parent_of(&self.plugins, path)?;
            if let Some(bytes) = data {
                let saved = format!("old-{}", self.undo.len());
                dir.rename(name, &self.work, &saved)?;
                let verified = read_file(&self.work, &saved, bytes.len()).and_then(|original| {
                    ensure!(original == *bytes, "file changed before publication");
                    Ok(())
                });
                self.undo.push((
                    path.clone(),
                    Undo::ReturnFile {
                        saved: saved.clone(),
                        expected: verified.as_ref().ok().map(|_| (bytes.len(), digest(bytes))),
                    },
                ));
                verified?;
                if after.contains_key(path) {
                    modes.insert(path, self.work.symlink_metadata(saved)?.permissions());
                }
            } else {
                let mode = open_child(&dir, name)?.dir_metadata()?.permissions();
                if remove_empty(&dir, name)? {
                    self.undo.push((path.clone(), Undo::ReturnDirectory(mode)));
                }
            }
        }
        for (path, data) in after.iter().filter(|(p, v)| before.get(*p) != Some(*v)) {
            let (dir, name) = parent_of(&self.plugins, path)?;
            if let Some(bytes) = data {
                let mut file = self
                    .work
                    .open_with("new", OpenOptions::new().create_new(true).write(true))?;
                file.write_all(bytes)?;
                file.sync_all()?;
                // Link a complete staged file into a vacant name. Unlike rename
                // this cannot overwrite an operator file created after validation.
                self.work
                    .hard_link("new", &dir, name)
                    .with_context(|| format!("publish {path:?} into a vacant destination"))?;
                self.undo.push((
                    path.clone(),
                    Undo::DeleteFile {
                        len: bytes.len(),
                        hash: digest(bytes),
                    },
                ));
                self.work.remove_file("new")?;
                if let Some(mode) = modes.remove(path) {
                    file.set_permissions(mode)?;
                }
            } else {
                dir.create_dir(name)
                    .with_context(|| format!("create vacant distribution directory {path:?}"))?;
                let meta = open_child(&dir, name)?.dir_metadata()?;
                self.undo.push((
                    path.clone(),
                    Undo::DeleteDirectory((meta.dev(), meta.ino())),
                ));
            }
        }
        Ok(())
    }

    fn check(&self, path: &str, undo: &Undo) -> Result<()> {
        let absent = matches!(undo, Undo::ReturnFile { .. } | Undo::ReturnDirectory(_));
        let (dir, name) = match parent_of(&self.plugins, path) {
            Err(e)
                if absent
                    && e.downcast_ref::<std::io::Error>().is_some_and(|e| {
                        matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                    }) =>
            {
                return Ok(())
            }
            result => result?,
        };
        match undo {
            Undo::ReturnFile { .. } | Undo::ReturnDirectory(_) => {
                match dir.symlink_metadata(name) {
                    Err(e) if e.kind() == ErrorKind::NotFound => (),
                    Err(e) => return Err(e.into()),
                    Ok(_) => bail!("file appeared before rollback at {path:?}"),
                }
            }
            Undo::DeleteFile { len, hash } => ensure!(
                digest(&read_file(&dir, name, *len)?) == *hash,
                "file changed before rollback at {path:?}"
            ),
            Undo::DeleteDirectory(id) => {
                let meta = open_child(&dir, name)?.dir_metadata()?;
                ensure!(
                    (meta.dev(), meta.ino()) == *id,
                    "directory changed before rollback at {path:?}"
                );
            }
        }
        Ok(())
    }

    fn check_directory_replacement(
        dir: &Dir,
        prefix: &str,
        final_state: &BTreeMap<&str, &Undo>,
    ) -> Result<()> {
        // Restoring a file at this location requires the entire replacement
        // directory to disappear. Detect runtime additions before undoing anything.
        for item in dir.entries()? {
            let name = item?
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("untracked directory entry blocks rollback"))?;
            let path = format!("{prefix}/{name}");
            match final_state.get(path.as_str()) {
                Some(Undo::DeleteDirectory(_)) => {
                    Self::check_directory_replacement(&open_child(dir, &name)?, &path, final_state)?
                }
                Some(Undo::DeleteFile { .. }) => (),
                _ => bail!("untracked entry blocks restoration of the previous file"),
            }
        }
        Ok(())
    }

    fn return_moved(&self, saved: &str, dir: &Dir, name: &str) -> Result<()> {
        if self.work.symlink_metadata(saved)?.is_dir() {
            // An operator replaced the expected file with a directory during
            // rename. Return the actual directory intact, including its children.
            ensure!(
                matches!(dir.symlink_metadata(name), Err(e) if e.kind() == ErrorKind::NotFound),
                "rollback destination is occupied"
            );
            self.work.rename(saved, dir, name)?;
        } else {
            self.work.hard_link(saved, dir, name)?;
            self.work.remove_file(saved)?;
        }
        Ok(())
    }

    fn restore(mut self) -> Result<()> {
        let restore = (|| -> Result<()> {
            // Check the whole final state before restoring the first entry.
            let final_state: BTreeMap<_, _> =
                self.undo.iter().map(|(p, u)| (p.as_str(), u)).collect();
            for (path, undo) in &final_state {
                self.check(path, undo)?;
            }
            for (path, undo) in &self.undo {
                if let Undo::ReturnFile {
                    saved,
                    expected: Some((len, hash)),
                } = undo
                {
                    ensure!(
                        digest(&read_file(&self.work, saved, *len)?) == *hash,
                        "previous distribution file changed before rollback"
                    );
                }
                if matches!(undo, Undo::ReturnFile { .. })
                    && matches!(
                        final_state.get(path.as_str()),
                        Some(Undo::DeleteDirectory(_))
                    )
                {
                    let (parent, name) = parent_of(&self.plugins, path)?;
                    Self::check_directory_replacement(
                        &open_child(&parent, name)?,
                        path,
                        &final_state,
                    )?;
                }
            }
            while let Some((path, undo)) = self.undo.pop() {
                self.check(&path, &undo)?;
                let (dir, name) = parent_of(&self.plugins, &path)?;
                match undo {
                    Undo::ReturnFile { saved, .. } => self.return_moved(&saved, &dir, name)?,
                    Undo::DeleteFile { len, hash } => {
                        let rejected = format!("rejected-{}", self.undo.len());
                        dir.rename(name, &self.work, &rejected)?;
                        let intact = read_file(&self.work, &rejected, len)
                            .map(|bytes| digest(&bytes) == hash);
                        if !matches!(intact, Ok(true)) {
                            self.return_moved(&rejected, &dir, name)?;
                            bail!("file changed during rollback at {path:?}");
                        }
                    }
                    Undo::ReturnDirectory(mode) => {
                        dir.create_dir(name)?;
                        open_child(&dir, name)?.set_permissions(".", mode)?;
                    }
                    Undo::DeleteDirectory(_) => {
                        remove_empty(&dir, name)?;
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = restore {
            self.work.into_dir()?;
            return Err(error).context(
                "rollback stopped with previous Python files retained in the plugins staging directory",
            );
        }
        Ok(())
    }
}

#[derive(Debug)]
#[must_use = "accept or roll back the staged local Python change"]
pub(crate) struct LocalChange(Option<Publication>);

impl LocalChange {
    pub(super) fn unchanged() -> Self {
        Self(None)
    }

    pub(super) fn publish(plugins: Dir, before: &Tree, after: &Tree) -> Result<Self> {
        let work = TempDir::new_in(&plugins)?;
        let mut publication = Publication {
            plugins,
            work,
            undo: Vec::new(),
        };
        if let Err(error) = publication.apply(before, after) {
            publication.restore().with_context(|| {
                format!("restoring previous files after publication failed ({error:#})")
            })?;
            return Err(error);
        }
        Ok(Self(Some(publication)))
    }

    pub(crate) fn changed(&self) -> bool {
        self.0.is_some()
    }
    pub(crate) fn accept(mut self) {
        self.0.take();
    }
    pub(crate) fn rollback(mut self) -> Result<()> {
        self.restore()
    }

    fn restore(&mut self) -> Result<()> {
        if let Some(change) = self.0.take() {
            let _guard = PUBLICATION.lock().unwrap_or_else(|e| e.into_inner());
            change.restore()?;
        }
        Ok(())
    }
}

impl Drop for LocalChange {
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            eprintln!("Could not restore local Python distribution: {error:#}");
        }
    }
}
