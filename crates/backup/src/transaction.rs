use std::{
    collections::BTreeSet,
    fs::{self, File, FileTimes},
    io::{self, BufReader, Write},
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

use crate::{
    archive::{Attributes, Tree, MAX_ENTRIES},
    paths::{self, metadata, private_dir, private_file, rename, sync_dir},
    sqlite::Images,
};

const OWNER: &str = "pagermaid-backup-workspace-v1";
const DRAFT: &str = "plan.tmp";
const PENDING: &str = "rollback.json";
const DONE: &str = "committed.json";
const MAX_PLAN_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    name: String,
    existed: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Plan {
    #[serde(skip)]
    scope: paths::Scope,
    // Only directories absent at preflight are owned by the undo journal.
    directories: Vec<String>,
    files: Vec<Change>,
}

fn sibling(target: &Path, index: usize, suffix: &str) -> PathBuf {
    target.with_file_name(format!("{}{index}.{suffix}", paths::SIBLING_PREFIX))
}

fn discard(path: &Path) -> Result<()> {
    if let Some(meta) = metadata(path)? {
        ensure!(
            meta.is_file(),
            "expected scratch file at {}",
            path.display()
        );
        remove_regular(path)?;
        sync_dir(path.parent().context("missing file parent")?)?;
    }
    Ok(())
}

pub(crate) fn remove_regular(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::{
            fs::OpenOptions,
            os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
        };
        use windows_sys::Win32::Storage::FileSystem::{
            FileDispositionInfoEx, SetFileInformationByHandle, DELETE,
            FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
            FILE_DISPOSITION_INFO_EX,
        };
        match fs::remove_file(path) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                // Unlink a read-only original after commit without changing the
                // attributes of any other hard link to that file.
                let handle = OpenOptions::new().access_mode(DELETE).open(path)?;
                let info = FILE_DISPOSITION_INFO_EX {
                    Flags: FILE_DISPOSITION_FLAG_DELETE
                        | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
                };
                // The handle and the correctly sized input structure stay live during the call.
                if unsafe {
                    SetFileInformationByHandle(
                        handle.as_raw_handle(),
                        FileDispositionInfoEx,
                        (&info as *const FILE_DISPOSITION_INFO_EX).cast(),
                        std::mem::size_of_val(&info) as u32,
                    )
                } == 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            }
            result => result,
        }
    }
    #[cfg(not(windows))]
    fs::remove_file(path)
}

impl Plan {
    pub(crate) fn build(root: &Path, tree: &Tree, images: &Images) -> Result<Self> {
        let mut directories = Vec::new();
        for dir in &tree.dirs {
            match paths::inspect(root, dir)? {
                Some(meta) => ensure!(meta.is_dir(), "expected a destination directory at {dir:?}"),
                None => directories.push(dir.clone()),
            }
        }
        let names: BTreeSet<_> = tree.files.keys().chain(&images.remove).collect();
        let mut files = Vec::new();
        for name in names {
            tree.scope.validate(name, false)?;
            ensure!(
                !paths::live_file(name) && !tree.dirs.contains(name),
                "protected destination: {name:?}"
            );
            let existed = match paths::inspect(root, name)? {
                Some(meta) => {
                    ensure!(meta.is_file(), "expected a destination file at {name:?}");
                    true
                }
                None => false,
            };
            if !existed && !tree.files.contains_key(name) {
                continue; // no stale sidecar to remove
            }
            let target = root.join(name);
            for suffix in ["old", "new"] {
                ensure!(
                    metadata(&sibling(&target, files.len(), suffix))?.is_none(),
                    "restore scratch already exists for {name:?}"
                );
            }
            files.push(Change {
                name: name.clone(),
                existed,
            });
        }
        Ok(Self {
            scope: tree.scope,
            directories,
            files,
        })
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.directories.len() + self.files.len() <= MAX_ENTRIES,
            "oversized restore journal"
        );
        ensure!(
            self.directories.windows(2).all(|p| p[0] < p[1]),
            "invalid directory order in restore journal"
        );
        let mut tree = Tree::new(self.scope);
        for dir in &self.directories {
            tree.add(dir, None)?;
        }
        for change in &self.files {
            ensure!(
                !paths::live_file(&change.name),
                "process file in restore journal"
            );
            tree.add(&change.name, Some(Attributes { mode: 0, mtime: 0 }))?;
        }
        Ok(())
    }

    pub(crate) fn publish(&self, work: &Path) -> Result<()> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        ensure!(
            bytes.len() as u64 <= MAX_PLAN_BYTES,
            "restore journal exceeds size limit"
        );
        let mut output = private_file(&work.join(DRAFT))?;
        output.write_all(&bytes)?;
        output.sync_all()?;
        drop(output);
        rename(&work.join(DRAFT), &work.join(PENDING))?;
        Ok(())
    }

    pub(crate) fn apply(
        &self,
        root: &Path,
        work: &Path,
        tree: &Tree,
        images: &Images,
    ) -> Result<()> {
        for name in &self.directories {
            let dir = root.join(name);
            tree.scope.create_dir(&dir)?;
            sync_dir(dir.parent().context("missing destination parent")?)?;
        }
        for (index, change) in self.files.iter().enumerate() {
            let target = root.join(&change.name);
            if let Some(attrs) = tree.files.get(&change.name) {
                let source = images
                    .snapshots
                    .get(&change.name)
                    .cloned()
                    .unwrap_or_else(|| work.join("payload").join(&change.name));
                let pending = sibling(&target, index, "new");
                let mut dest = tree.scope.create_file(&pending)?;
                io::copy(&mut File::open(source)?, &mut dest)?;
                let time = UNIX_EPOCH
                    .checked_add(Duration::from_secs(attrs.mtime))
                    .context("invalid backup timestamp")?;
                dest.set_times(FileTimes::new().set_modified(time))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    dest.set_permissions(fs::Permissions::from_mode(attrs.mode & 0o777))?;
                }
                #[cfg(windows)]
                if attrs.mode & 0o222 == 0 {
                    let mut perm = dest.metadata()?.permissions();
                    perm.set_readonly(true);
                    dest.set_permissions(perm)?;
                }
                dest.sync_all()?;
            }
            if change.existed {
                rename(&target, &sibling(&target, index, "old"))?;
            }
            if tree.files.contains_key(&change.name) {
                rename(&sibling(&target, index, "new"), &target)?;
            }
        }
        Ok(())
    }

    fn finish(&self, root: &Path, committed: bool) -> Result<()> {
        for (index, change) in self.files.iter().enumerate().rev() {
            let target = root.join(&change.name);
            let current = paths::inspect(root, &change.name)?;
            ensure!(
                current.as_ref().is_none_or(|m| m.is_file()),
                "invalid destination during recovery"
            );
            let old = sibling(&target, index, "old");
            if committed {
                discard(&old)?;
            } else if change.existed {
                if let Some(meta) = metadata(&old)? {
                    ensure!(
                        meta.is_file(),
                        "invalid saved original for {:?}",
                        change.name
                    );
                    #[cfg(windows)]
                    if current.as_ref().is_some_and(|m| m.permissions().readonly()) {
                        discard(&target)?;
                    }
                    rename(&old, &target)?;
                } else {
                    ensure!(current.is_some(), "missing original for {:?}", change.name);
                }
            } else {
                discard(&target)?;
            }
            discard(&sibling(&target, index, "new"))?;
            // A previous process may have completed an undo rename but died
            // before syncing it. Make that state durable before retiring the plan.
            let parent = target.parent().context("missing recovery parent")?;
            if metadata(parent)?.is_some() {
                sync_dir(parent)?;
            }
        }
        if !committed {
            for name in self.directories.iter().rev() {
                let path = root.join(name);
                if paths::inspect(root, name)?.is_some() {
                    // Never remove unrelated files placed in this directory.
                    fs::remove_dir(&path)?;
                    sync_dir(path.parent().context("missing directory parent")?)?;
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn commit(work: &Path) -> Result<()> {
    if let Err(err) = rename(&work.join(PENDING), &work.join(DONE)) {
        // A directory fsync can fail after the rename took effect. Re-arm
        // rollback before reporting a failed commit.
        if metadata(&work.join(DONE))?.is_some() {
            rename(&work.join(DONE), &work.join(PENDING))?;
        }
        return Err(err.into());
    }
    Ok(())
}

pub(crate) fn recover(root: &Path) -> Result<()> {
    recover_for(root, paths::Scope::Instance)
}

pub(crate) fn recover_for(root: &Path, scope: paths::Scope) -> Result<()> {
    let work = root.join(scope.workspace());
    let Some(meta) = metadata(&work)? else {
        return Ok(());
    };
    ensure!(meta.is_dir(), "expected backup workspace directory");
    // The empty directory case covers a crash immediately before the marker
    // is created or immediately after the final marker has been discarded.
    if fs::read_dir(&work)?.next().is_some() {
        ensure!(
            metadata(&work.join(OWNER))?.is_some_and(|m| m.is_file() && m.len() == 0),
            "unrecognized backup workspace at {}",
            work.display()
        );
        for entry in fs::read_dir(&work)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_str().context("invalid backup workspace entry")?;
            let meta = metadata(&entry.path())?.context("missing workspace entry")?;
            ensure!(
                match name {
                    OWNER | DRAFT | PENDING | DONE => meta.is_file(),
                    "payload" | "snapshots" => meta.is_dir(),
                    _ => false,
                },
                "unexpected entry in backup workspace: {name:?}"
            );
        }
        let pending = metadata(&work.join(PENDING))?.is_some();
        let done = metadata(&work.join(DONE))?.is_some();
        ensure!(!(pending && done), "conflicting restore journals");
        if pending || done {
            let path = work.join(if done { DONE } else { PENDING });
            let input = File::open(&path)?;
            ensure!(
                input.metadata()?.len() <= MAX_PLAN_BYTES,
                "oversized restore journal"
            );
            let mut plan: Plan = serde_json::from_reader(BufReader::new(input))?;
            plan.scope = scope;
            plan.validate()?;
            plan.finish(root, done)?;
            discard(&path)?;
        }
        for dir in ["payload", "snapshots"] {
            let path = work.join(dir);
            if metadata(&path)?.is_some() {
                fs::remove_dir_all(path)?;
            }
        }
        discard(&work.join(DRAFT))?;
        sync_dir(&work)?;
        discard(&work.join(OWNER))?;
    }
    fs::remove_dir(work)?;
    sync_dir(root)?;
    Ok(())
}

pub(crate) fn staged(root: &Path, action: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    staged_for(root, paths::Scope::Instance, action)
}

pub(crate) fn staged_for(
    root: &Path,
    scope: paths::Scope,
    action: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let work = root.join(scope.workspace());
    scope
        .create_dir(&work)
        .context("create private backup workspace")?;
    let result = (|| {
        private_file(&work.join(OWNER))?.sync_all()?;
        sync_dir(&work)?;
        sync_dir(root)?;
        private_dir(&work.join("payload"))?;
        private_dir(&work.join("snapshots"))?;
        action(&work)
    })();
    let cleanup = recover_for(root, scope);
    match (result, cleanup) {
        (Err(error), Err(recovery)) => Err(error.context(format!(
            "restore recovery incomplete ({recovery:#}); saved originals retained for retry"
        ))),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(error)) => {
            // Publication already committed. The committed journal makes
            // cleanup retryable without converting success into a rollback.
            tracing::warn!("backup workspace cleanup deferred: {error:#}");
            Ok(())
        }
        (Ok(()), Ok(())) => Ok(()),
    }
}
