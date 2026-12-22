use super::*;
use rusqlite::OpenFlags;
use std::{
    fs::{FileTimes, Metadata},
    time::Duration,
};

fn copy_sibling(source: &Path, data: &Path) -> Result<NamedTempFile> {
    let mut input = File::open(source)?;
    let meta = input.metadata()?;
    let mut pending = pending_file(data)?;
    ensure!(
        io::copy(&mut input, &mut pending)? == meta.len(),
        "file changed during migration"
    );
    pending
        .as_file()
        .set_times(FileTimes::new().set_modified(meta.modified()?))?;
    // New files containing session or configuration data stay owner-private.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // The caller may have read the old file through group permissions.
        // The independently owned copy must remain readable by its new owner.
        let permissions = meta.permissions();
        let access = if permissions.readonly() { 0o400 } else { 0o600 };
        pending
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(
                access | (permissions.mode() & 0o100),
            ))?;
    }
    #[cfg(windows)]
    pending.as_file().set_permissions(meta.permissions())?;
    pending.as_file().sync_all()?;
    Ok(pending)
}

fn unchanged(path: &Path, before: Option<&Metadata>) -> Result<()> {
    let now = paths::metadata(path)?;
    let same = match (before, now) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            #[cfg(unix)]
            let identity = {
                use std::os::unix::fs::MetadataExt;
                left.dev() == right.dev() && left.ino() == right.ino()
            };
            #[cfg(windows)]
            let identity = {
                use std::os::windows::fs::MetadataExt;
                left.creation_time() == right.creation_time()
            };
            #[cfg(not(any(unix, windows)))]
            let identity = true;
            identity && left.len() == right.len() && left.modified()? == right.modified()?
        }
        _ => false,
    };
    ensure!(same, "migration input changed: {}", path.display());
    Ok(())
}

fn keep_previous(dest: &Path, stamp: &str, meta: &Metadata) -> Result<()> {
    let dir = dest.parent().context("missing migration directory")?;
    let stem = dest
        .file_stem()
        .and_then(|p| p.to_str())
        .context("invalid backup name")?;
    let ext = dest
        .extension()
        .and_then(|s| s.to_str())
        .map_or(String::new(), |s| format!(".{s}"));
    let mut pending = copy_sibling(dest, dir)?;
    unchanged(dest, Some(meta))?;
    for index in 0u64.. {
        let suffix = if index == 0 {
            String::new()
        } else {
            format!(".{index}")
        };
        let saved = dir.join(format!("{stem}.{stamp}{suffix}{ext}"));
        // An orphan WAL under the chosen name must not attach to this backup.
        if has_sidecars(&saved)? {
            continue;
        }
        match pending.persist_noclobber(saved) {
            Ok(_) => return Ok(paths::sync_dir(dir)?),
            Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => pending = err.file,
            Err(err) => return Err(err.error.into()),
        }
    }
    unreachable!()
}

pub(super) fn has_sidecars(main: &Path) -> Result<bool> {
    let mut found = false;
    for suffix in sqlite::SIDECARS {
        let mut path = main.as_os_str().to_owned();
        path.push(suffix);
        if let Some(meta) = paths::metadata(Path::new(&path))? {
            ensure!(meta.is_file(), "invalid SQLite companion");
            paths::require_single_link(Path::new(&path))?;
            found = true;
        }
    }
    Ok(found)
}

fn database(path: &Path) -> Result<bool> {
    let companions = has_sidecars(path)?;
    let Some(meta) = paths::metadata(path)? else {
        ensure!(!companions, "orphaned SQLite companion without database");
        return Ok(false);
    };
    ensure!(meta.is_file(), "expected a regular migration input");
    let is_db = sqlite::database(path)?;
    ensure!(
        is_db
            || (!companions
                && !path
                    .extension()
                    .is_some_and(|s| s.eq_ignore_ascii_case("session"))),
        "invalid SQLite session or unexpected companion"
    );
    if is_db {
        paths::require_single_link(path)?;
    }
    Ok(is_db)
}

fn settle(path: &Path) -> Result<()> {
    // A multi-database rollback must be completed with all original databases
    // together. SQLite stores that coordinator's name and a trailer in the
    // rollback journal. Do not follow it from a standalone migration input.
    let mut journal = path.as_os_str().to_owned();
    journal.push("-journal");
    if paths::metadata(Path::new(&journal))?.is_some_and(|m| m.len() >= 16) {
        use std::io::{Read, Seek, SeekFrom};
        let mut reader = File::open(journal)?;
        reader.seek(SeekFrom::End(-16))?;
        let mut trailer = [0; 16];
        reader.read_exact(&mut trailer)?;
        ensure!(
            trailer[..4] == [0; 4]
                || trailer[8..] != [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7],
            "recover the multi-database rollback journal with its original owner"
        );
    }

    let db = pagermaid_sqlite::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(Duration::from_millis(250))?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE")?;
    let check: String = db.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
    ensure!(check == "ok", "invalid migration database");
    db.execute_batch("COMMIT")?;
    let busy: i64 = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
    ensure!(busy == 0, "SQLite session is in use");
    db.close().map_err(|(_, err)| err)?;
    ensure!(
        !has_sidecars(path)?,
        "SQLite companions still in use; stop the database owner"
    );
    Ok(())
}

/// Move an explicitly named pre-1.4.2 file into data/. SQLite owners must be
/// stopped. The old destination backup is durable before publication; a crash
/// between publication and source removal leaves both copies intact.
pub fn rename(instance: &Path, old: &Path, need_backup: bool, stamp: &str) -> Result<()> {
    let root = paths::root(instance)?;
    let member = relative(&root, old)?;
    ensure!(
        !member.contains('/'),
        "expected a file in the pre-1.4.2 instance root"
    );
    ensure!(
        sqlite::sidecar_of(&member).is_none() && !paths::live_file(&format!("data/{member}")),
        "cannot migrate a SQLite companion or process file independently"
    );
    let source = root.join(&member);
    let _lock = operation_lock(&root)?;
    let Some(meta) = paths::metadata(&source)? else {
        ensure!(
            !has_sidecars(&source)?,
            "orphaned SQLite companion for missing source"
        );
        return Ok(());
    };
    ensure!(meta.is_file(), "migration source must be a regular file");
    ensure!(
        stamp.len() == 19
            && stamp
                .bytes()
                .enumerate()
                .all(|(i, b)| if [4, 7, 10, 13, 16].contains(&i) {
                    b == b'-'
                } else {
                    b.is_ascii_digit()
                }),
        "invalid migration backup timestamp"
    );
    create_dirs(&root, "data")?;
    let data = root.join("data");
    let dest = data.join(&member);
    ensure!(
        paths::metadata(&dest)?.is_none_or(|m| m.is_file()),
        "migration destination must be a regular file"
    );
    let lock_path = root.join(".pagermaid-rust.lock");
    ensure!(
        paths::metadata(&lock_path)?.is_none_or(|m| m.is_file()),
        "invalid instance owner lock"
    );
    let owner = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    let offline = match owner.try_lock() {
        Ok(()) => true,
        Err(std::fs::TryLockError::WouldBlock) => false,
        Err(std::fs::TryLockError::Error(err)) => return Err(err.into()),
    };
    // The worker opens the service store even in standalone mode, without a
    // parent lock. Neither live native store is a pre-1.4.2 migration target.
    ensure!(
        !matches!(
            paths::identity(&member).as_str(),
            "DATA.SQLITE" | "PAGERMAID-RUST.SESSION"
        ),
        "cannot replace a native store from the legacy worker"
    );
    ensure!(
        paths::metadata(&root.join(paths::WORK))?.is_none(),
        "finish the pending instance restore before migrating"
    );
    let source_db = database(&source)?;
    let target_db = database(&dest)?;
    ensure!(
        offline || !(source_db || target_db),
        "stop the instance before migrating SQLite files"
    );
    if source_db {
        settle(&source)?;
    }
    if target_db {
        settle(&dest)?;
    }
    let original = paths::metadata(&source)?.context("missing migration source")?;
    let previous = paths::metadata(&dest)?;
    let pending = copy_sibling(&source, &data)?;
    if need_backup {
        if let Some(meta) = previous.as_ref() {
            keep_previous(&dest, stamp, meta)?;
        }
    }
    unchanged(&source, Some(&original))?;
    unchanged(&dest, previous.as_ref())?;
    ensure!(
        !source_db || !has_sidecars(&source)?,
        "source SQLite journal reappeared"
    );
    ensure!(
        !target_db || !has_sidecars(&dest)?,
        "destination SQLite journal reappeared"
    );
    paths::rename(&pending.into_temp_path(), &dest)?;
    unchanged(&source, Some(&original))?;
    ensure!(
        !source_db || !has_sidecars(&source)?,
        "source SQLite journal reappeared"
    );
    transaction::remove_regular(&source)?;
    paths::sync_dir(&root)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn stages_on_the_destination_filesystem_before_publishing() -> Result<()> {
        let inputs = tempfile::tempdir()?;
        let other = std::env::var_os("PAGERMAID_TEST_OTHER_VOLUME");
        let data = match &other {
            Some(parent) => tempfile::tempdir_in(parent)?,
            None => tempfile::tempdir()?,
        };
        if other.is_some() {
            let probe = inputs.path().join("volume-probe");
            fs::write(&probe, b"probe")?;
            assert_eq!(
                fs::rename(probe, data.path().join("volume-probe"))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::CrossesDevices
            );
        }
        let source = inputs.path().join("config.yml");
        let dest = data.path().join("config.yml");
        fs::write(&source, b"incoming")?;
        fs::write(&dest, b"previous")?;
        {
            let abandoned = copy_sibling(&source, data.path())?;
            assert_eq!(abandoned.path().parent(), Some(data.path()));
        }
        assert_eq!(fs::read(&source)?, b"incoming");
        assert_eq!(fs::read(&dest)?, b"previous");
        let pending = copy_sibling(&source, data.path())?;
        paths::rename(&pending.into_temp_path(), &dest)?;
        assert_eq!(fs::read(&dest)?, b"incoming");
        assert_eq!(fs::read(&source)?, b"incoming");
        Ok(())
    }
}
