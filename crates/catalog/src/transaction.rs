//! A file and its manifests may be on different filesystems. Stage beside each
//! destination, publish complete files, and undo earlier publications on error.

use std::io::{ErrorKind, Read, Write};

use anyhow::{anyhow, ensure, Context, Result};
use cap_fs_ext::{FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions, Permissions};
use cap_tempfile::TempDir;

/// Only direct regular files can be read. Both the check and the open are relative
/// to an instance directory handle. The open itself refuses to follow a symlink.
pub(crate) fn read_file(dir: &Dir, name: &str) -> Result<Option<Vec<u8>>> {
    read_checked(dir, name, None)
}

pub(crate) fn read_checked(
    dir: &Dir,
    name: &str,
    package_limit: Option<u64>,
) -> Result<Option<Vec<u8>>> {
    let metadata = match dir.symlink_metadata(name) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("inspect {name}")),
    };
    ensure!(metadata.is_file(), "expected a regular file at {name}");
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let file = dir
        .open_with(name, &options)
        .with_context(|| format!("open {name}"))?;
    let opened = file.metadata()?;
    ensure!(opened.is_file(), "expected a regular file at {name}");
    // Bounded package reads feed an upload, activation or local move. A hard-link
    // alias must not turn an unrelated instance file into an exportable package.
    if package_limit.is_some() {
        ensure!(opened.nlink() == 1, "refusing a hard-linked plugin file");
    }
    let limit = package_limit.unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    ensure!(opened.len() <= limit, "file exceeds catalog byte limit");
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= limit,
        "file exceeds catalog byte limit"
    );
    Ok(Some(bytes))
}

#[derive(Default)]
pub(crate) struct Transaction<'d> {
    changes: Vec<Change<'d>>,
}

struct Change<'d> {
    dir: &'d Dir,
    name: String,
    before: Option<Vec<u8>>,
    staged: TempDir,
    after: Option<Vec<u8>>,
}

impl<'d> Transaction<'d> {
    pub fn stage(
        &mut self,
        dir: &'d Dir,
        name: &str,
        before: Option<&[u8]>,
        after: Option<&[u8]>,
    ) -> Result<()> {
        self.stage_with_permissions(dir, name, before, after, None)
    }

    pub fn stage_with_permissions(
        &mut self,
        dir: &'d Dir,
        name: &str,
        before: Option<&[u8]>,
        after: Option<&[u8]>,
        restored_mode: Option<Permissions>,
    ) -> Result<()> {
        if before == after {
            return Ok(());
        }
        let staged = TempDir::new_in(dir)?;
        let permissions = if before.is_some() {
            Some(dir.symlink_metadata(name)?.permissions())
        } else {
            restored_mode
        };
        for (key, bytes) in [("old", before), ("new", after)] {
            if let Some(bytes) = bytes {
                let mut file = staged.create(key)?;
                file.write_all(bytes)?;
                if let Some(mode) = &permissions {
                    file.set_permissions(mode.clone())?;
                }
                file.sync_all()?;
            }
        }
        self.changes.push(Change {
            dir,
            name: name.to_owned(),
            before: before.map(<[u8]>::to_vec),
            staged,
            after: after.map(<[u8]>::to_vec),
        });
        Ok(())
    }

    pub fn commit(self) -> Result<()> {
        for (i, change) in self.changes.iter().enumerate() {
            if let Err(error) = change.publish() {
                let mut failures = Vec::new();
                for previous in self.changes[..i].iter().rev() {
                    if let Err(e) = previous.restore() {
                        failures.push(format!("{}: {e}", previous.name));
                    }
                }
                if !failures.is_empty() {
                    return Err(anyhow!(
                        "{error:#}; catalog rollback failed for {}",
                        failures.join(", ")
                    ));
                }
                return Err(error).with_context(|| format!("publish {}", change.name));
            }
        }
        Ok(())
    }
}

impl Change<'_> {
    fn publish(&self) -> Result<()> {
        ensure!(
            read_file(self.dir, &self.name)? == self.before,
            "{} changed during publication",
            self.name
        );
        match (self.after.is_some(), self.before.is_some()) {
            // Link the complete staged file without replacing a file that appeared meanwhile.
            (true, false) => self.staged.hard_link("new", self.dir, &self.name)?,
            (true, true) => self.staged.rename("new", self.dir, &self.name)?,
            (false, _) => self.dir.remove_file(&self.name)?,
        }
        Ok(())
    }

    fn restore(&self) -> Result<()> {
        ensure!(
            read_file(self.dir, &self.name)? == self.after,
            "{} changed before rollback",
            self.name
        );
        if self.before.is_some() {
            self.staged.rename("old", self.dir, &self.name)?;
        } else {
            self.dir.remove_file(&self.name)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cap_std::ambient_authority;

    #[test]
    fn failure_after_publication_restores_old_bytes_and_retains_new_user_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(tmp.path(), ambient_authority()).unwrap();
        dir.write("code", b"original").unwrap();
        let mut tx = Transaction::default();
        tx.stage(&dir, "code", Some(b"original"), Some(b"changed"))
            .unwrap();
        tx.stage(&dir, "meta", None, Some(b"catalog data")).unwrap();
        dir.write("meta", b"user data").unwrap();
        assert!(tx.commit().is_err());
        assert_eq!(dir.read("code").unwrap(), b"original");
        assert_eq!(dir.read("meta").unwrap(), b"user data");
        assert_eq!(dir.entries().unwrap().count(), 2);
    }
}
