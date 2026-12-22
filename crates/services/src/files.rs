//! Atomic publication of the existing deployment files. Temporary files reside
//! on the target filesystem. Keep an administrator's existing file permissions.

use std::{
    fs,
    io::{self, Write},
    path::Path,
    time::SystemTime,
};

use anyhow::{Context, Result};

#[derive(PartialEq, Eq)]
pub(crate) struct Stamp {
    modified: SystemTime,
    size: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(windows)]
    created: u64,
}

pub(crate) fn stamp(path: &Path) -> Result<Option<Stamp>> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    Ok(Some(Stamp {
        modified: meta.modified()?,
        size: meta.len(),
        #[cfg(unix)]
        inode: std::os::unix::fs::MetadataExt::ino(&meta),
        #[cfg(windows)]
        created: std::os::windows::fs::MetadataExt::creation_time(&meta),
    }))
}

pub(crate) fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

pub(crate) fn publish(path: &Path, bytes: &[u8]) -> Result<()> {
    publish_checked(path, bytes, || Ok(()))
}

/// Detect edits by external config writers after the replacement is staged and
/// flushed. Native writers already share the SQLite writer lock.
pub(crate) fn publish_config(path: &Path, bytes: &[u8], expected: Option<&[u8]>) -> Result<()> {
    publish_checked(path, bytes, || {
        anyhow::ensure!(
            read(path)?.as_deref() == expected,
            "data/config.yml was edited concurrently; retry the change"
        );
        Ok(())
    })
}

fn publish_checked(path: &Path, bytes: &[u8], check: impl FnOnce() -> Result<()>) -> Result<()> {
    // Preserve a deliberately configured symbolic link by replacing its target.
    let target = if path.is_symlink() {
        path.canonicalize()?
    } else {
        path.to_owned()
    };
    let directory = target.parent().context("missing settings directory")?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    if let Ok(previous) = fs::metadata(&target) {
        file.as_file().set_permissions(previous.permissions())?;
    }
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    check()?;
    file.persist(&target)
        .with_context(|| format!("publish {}", target.display()))?;
    #[cfg(unix)]
    fs::File::open(directory)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_concurrent_external_config_change_survives_publication() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.yml");
        let cached = b"external: previous\n";
        let latest = b"external: changed\n";
        fs::write(&path, latest)?;
        assert!(publish_config(&path, b"application_language: ja\n", Some(cached)).is_err());
        assert_eq!(fs::read(&path)?, latest);
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }
}
