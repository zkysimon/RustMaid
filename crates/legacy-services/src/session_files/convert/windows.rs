//! Secure the staging directory and file at creation. SQLite creates its
//! journal inside the directory and the file retains its protected DACL on move.
use pagermaid_backup::legacy::windows_security::{
    create_directory, create_file, Local, Security, DIRECTORY_DACL, FILE_DACL,
};
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use tempfile::{NamedTempFile, TempPath};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_READ, FILE_SHARE_WRITE,
};

const FILE_NAME: &str = "converted.session";

pub(super) struct StagingDirectory {
    path: PathBuf,
    // Do not share DELETE while SQLite uses path-based opens.
    pin: Option<File>,
}

impl Drop for StagingDirectory {
    fn drop(&mut self) {
        for suffix in super::SIDECARS {
            let _ = fs::remove_file(self.path.join(format!("{FILE_NAME}{suffix}")));
        }
        drop(self.pin.take());
        let _ = fs::remove_dir(&self.path);
    }
}

fn stage_inside(
    path: &Path,
    file_descriptor: &Local,
) -> io::Result<(StagingDirectory, NamedTempFile)> {
    let pin = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = pin.metadata()?;
    if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid session staging directory",
        ));
    }
    let directory_security = Security::read(&pin)?;
    directory_security.require_private(DIRECTORY_DACL)?;

    let name = path.join(FILE_NAME);
    let file = create_file(&name, file_descriptor)?;
    let staged = NamedTempFile::from_parts(file, TempPath::try_from_path(name)?);
    let file_security = Security::read(staged.as_file())?;
    file_security.require_private(FILE_DACL)?;
    // A directory substituted between CreateDirectoryW and open must not
    // grant a different owner control over the journal's inherited ACL.
    if !directory_security.same_owner(&file_security) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unexpected session staging owner",
        ));
    }
    Ok((
        StagingDirectory {
            path: path.to_owned(),
            pin: Some(pin),
        },
        staged,
    ))
}

pub(super) fn stage(parent: &Path) -> io::Result<(StagingDirectory, NamedTempFile)> {
    let directory_descriptor = Local::descriptor(DIRECTORY_DACL)?;
    let file_descriptor = Local::descriptor(FILE_DACL)?;
    // tempfile supplies random names and retries collisions. StagingDirectory
    // owns cleanup, since the name here is a directory rather than a file.
    let staged = tempfile::Builder::new()
        .prefix(".pagermaid-convert-")
        .disable_cleanup(true)
        .make_in(parent, |path| {
            create_directory(path, &directory_descriptor)?;
            let result = stage_inside(path, &file_descriptor);
            if result.is_err() {
                let _ = fs::remove_dir(path);
            }
            result
        })?;
    Ok(staged.into_file())
}

#[cfg(test)]
mod tests {
    use super::super::{open_writer, publish_new, pyrogram_file, telethon_file, tests::record};
    use super::*;
    use anyhow::Result;
    use pyo3::prelude::*;

    fn dacl(path: &Path) -> io::Result<String> {
        let handle = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        Security::read(&handle)?.dacl()
    }

    fn assert_private(path: &Path, protected: bool) -> io::Result<()> {
        let actual = dacl(path)?;
        let (control, rules) = actual.split_once('(').unwrap();
        if protected {
            assert!(control.contains('P'));
        }
        let mut trustees = Vec::new();
        for rule in rules.strip_suffix(')').unwrap().split(")(") {
            let ace: Vec<_> = rule.split(';').collect();
            assert_eq!(ace[0], "A");
            assert!(!ace[1].contains("IO"));
            assert_eq!(ace[2], "FA");
            trustees.push(ace[5]);
        }
        trustees.sort_unstable();
        assert_eq!(trustees, ["BA", "OW", "SY"]);
        Ok(())
    }

    #[test]
    fn both_exports_protect_new_files_under_a_shared_parent_and_preserve_existing_acls() {
        crate::run_embedded_test(|py| {
            let schema: String = py
                .import("pyrogram.storage.sqlite_storage")?
                .getattr("SCHEMA")?
                .extract()?;
            exercise(&schema).unwrap();
            Ok(())
        });
    }

    fn exercise(schema: &str) -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let parent = scratch.path().join("shared");
        create_directory(
            &parent,
            &Local::descriptor(
                "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;WD)",
            )?,
        )?;
        let control = parent.join("control");
        fs::write(&control, [])?;
        assert!(dacl(&control)?.contains(";;;WD)")); // Everyone can read ordinary children.
        let broad = Security::read(&File::open(&control)?)?;
        assert_eq!(
            broad.require_private(FILE_DACL).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );

        let session = record();
        let pyro = parent.join("pyro.session");
        pyrogram_file(&pyro, &session, None, schema)?;
        assert_private(&pyro, true)?;
        let tele = parent.join("telethon.session");
        telethon_file(&tele, &session)?;
        assert_private(&tele, true)?;

        let failed = parent.join("failed.session");
        let result = publish_new(&failed, |path| {
            let directory = path.parent().unwrap();
            assert_private(directory, true)?;
            assert!(fs::rename(directory, parent.join("in-use")).is_err());
            assert_private(path, true)?;
            let mut db = open_writer(path)?;
            let tx = db.transaction()?;
            tx.execute("CREATE TABLE fixture(n INTEGER)", [])?;
            let mut journal = path.as_os_str().to_owned();
            journal.push("-journal");
            assert_private(Path::new(&journal), false)?;
            anyhow::bail!("synthetic rollback")
        });
        assert_eq!(result.unwrap_err().to_string(), "synthetic rollback");
        assert_eq!(fs::read_dir(&parent)?.count(), 3);

        let existing = parent.join("managed.sqlite");
        let managed = Local::descriptor("D:P(A;;FA;;;OW)(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;WD)")?;
        drop(create_file(&existing, &managed)?);
        pagermaid_sqlite::open(&existing)?.execute("CREATE TABLE unrelated(n INTEGER)", [])?;
        let before = dacl(&existing)?;
        assert!(before.starts_with("D:P") && before.contains(";;;WD)"));
        telethon_file(&existing, &session)?;
        assert_eq!(dacl(&existing)?, before);
        let bytes = fs::read(&existing)?;
        assert!(telethon_file(&existing, &session).is_err());
        assert_eq!(dacl(&existing)?, before);
        assert!(fs::read(&existing)? == bytes);
        Ok(())
    }
}
