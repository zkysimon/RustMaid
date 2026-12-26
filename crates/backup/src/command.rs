//! A chat command selects one local archive. The supervisor keeps its receipt
//! in memory and never treats a pathname, filename, or digest from IPC as authority.
#[cfg(test)]
mod tests;
use std::{
    fs::File,
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};

use crate::{archive, legacy, paths, sqlite};

pub const FILENAME: &str = "pagermaid_backup.tar.gz";

/// Only the file with these exact bytes may be restored by the chat command.
#[derive(Clone)]
pub struct Receipt {
    root: PathBuf,
    contents: Contents,
}

#[derive(Clone, PartialEq, Eq)]
struct Contents {
    length: u64,
    digest: [u8; 32],
}

/// A private copy, verified before shutdown. Installation consumes the same
/// open file even if the operator replaces the named backup in the meantime.
pub struct Verified {
    root: PathBuf,
    input: Input,
}

enum Input {
    Local(File, Contents),
    Download(tempfile::TempDir, archive::Tree),
}

fn selected(name: &str) -> bool {
    let Some(leaf) = name
        .strip_prefix("data/")
        .filter(|leaf| !leaf.contains('/'))
    else {
        return true;
    };
    // Preserve the live authorization and Telegram update cursor across recovery.
    // Full deployment configuration and session backups are available via the offline CLI.
    let identity = paths::identity(leaf);
    identity != "CONFIG.YML"
        && !identity.contains(".SESSION")
        && ![".mp3", ".jpg", ".flac", ".ogg"]
            .iter()
            .any(|ext| leaf.contains(ext))
}

/// Runs only in the paired native executable's clean file process. In particular,
/// opening and closing candidate database files cannot release the account
/// process's POSIX SQLite locks. All output goes to the parent's local pipe.
pub fn write_snapshot(root: &Path, output: impl Write) -> Result<()> {
    let root = paths::root(root)?;
    let mut tree = archive::Tree::new(paths::Scope::Assets);
    let mut roots = vec!["data".into(), "plugins".into()];
    archive::inventory_roots(&mut tree, &mut roots, |name| Ok(root.join(name)), false)?;
    tree.files.retain(|name, _| selected(name));
    for name in tree.files.keys() {
        ensure!(
            paths::inspect(&root, name)?.is_some_and(|m| m.is_file()),
            "backup source changed"
        );
        paths::require_single_link(&root.join(name))?;
    }
    let scratch = tempfile::tempdir_in(&root)?;
    let snapshots = scratch.path().join("snapshots");
    legacy::private_dir(&snapshots)?;
    let images = sqlite::prepare(&root, &mut tree, &snapshots, None)?;
    archive::write(&root, &tree, &images.snapshots, output)
}

struct DigestReader<R> {
    input: R,
    hash: Sha256,
    length: u64,
}

impl<R> DigestReader<R> {
    fn new(input: R) -> Self {
        Self {
            input,
            hash: Sha256::new(),
            length: 0,
        }
    }

    fn finish(self) -> Contents {
        Contents {
            length: self.length,
            digest: self.hash.finalize().into(),
        }
    }
}

impl<R: Read> Read for DigestReader<R> {
    fn read(&mut self, block: &mut [u8]) -> io::Result<usize> {
        let n = self.input.read(block)?;
        self.hash.update(&block[..n]);
        self.length += n as u64;
        Ok(n)
    }
}

fn copy(input: impl Read, output: &mut File) -> Result<Contents> {
    let mut stream = DigestReader::new(input);
    io::copy(&mut stream, output)?;
    Ok(stream.finish())
}

/// The native executable and archive name are selected by the parent, never by
/// a plugin. A partial stream or failed child leaves the prior archive in place.
pub fn create(root: &Path, native_executable: &Path) -> Result<Receipt> {
    let root = paths::root(root)?;
    let _lock = legacy::operation_lock(&root)?;
    let output = paths::archive_path(&root, &root.join(FILENAME))?;
    let mut pending = legacy::pending_file(&root)?;
    let mut child = Command::new(native_executable)
        .arg("--root")
        .arg(&root)
        .arg("command-snapshot")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("start native backup reader")?;
    let result = copy(
        child.stdout.take().expect("piped snapshot"),
        pending.as_file_mut(),
    );
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let contents = result?;
    ensure!(
        status.success() && contents.length > 0,
        "native backup reader failed"
    );
    pending.as_file().sync_all()?;
    paths::rename(&pending.into_temp_path(), &output)?;
    Ok(Receipt { root, contents })
}

impl Receipt {
    pub fn document(&self) -> Result<Vec<u8>> {
        ensure!(
            self.contents.length <= 16 * 1024 * 1024,
            "backup too large for chat export"
        );
        let mut file = File::open(paths::archive_path(&self.root, &self.root.join(FILENAME))?)?;
        let mut bytes = Vec::new();
        Read::by_ref(&mut file)
            .take(self.contents.length + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 == self.contents.length
                && Sha256::digest(&bytes)[..] == self.contents.digest,
            "the local backup changed"
        );
        Ok(bytes)
    }

    pub fn verify(&self) -> Result<Verified> {
        let root = &self.root;
        require_clean(root)?;
        let path = paths::archive_path(root, &root.join(FILENAME))?;
        let source = File::open(path)?;
        ensure!(
            source.metadata()?.len() == self.contents.length,
            "the local backup changed"
        );
        let name = legacy::pending_file(root)?;
        let mut scratch = name.reopen()?;
        drop(name);
        let found = copy(source.take(self.contents.length + 1), &mut scratch)?;
        ensure!(found == self.contents, "the local backup changed");
        scratch.rewind()?;
        Ok(Verified {
            root: root.clone(),
            input: Input::Local(scratch, found),
        })
    }
}

/// A workspace appearing during a live cycle has no restart authorization.
/// The normal locked startup owns journal recovery after a process interruption.
pub fn require_clean(root: &Path) -> Result<()> {
    ensure!(
        paths::metadata(&root.join(paths::WORK))?.is_none(),
        "unresolved restore journal; stop the service and use offline recovery"
    );
    Ok(())
}

impl Verified {
    /// Extract once outside the live data trees. Only a validated archive
    /// can request shutdown. The supervisor publishes it after writers stop.
    pub fn from_document(root: &Path, bytes: &[u8]) -> Result<Self> {
        let root = paths::root(root)?;
        require_clean(&root)?;
        let stage = tempfile::tempdir_in(&root)?;
        let payload = stage.path().join("payload");
        legacy::private_dir(&payload)?;
        let tree = archive::extract(bytes, &payload)?;
        ensure!(
            !tree.files.is_empty()
                && tree
                    .files
                    .keys()
                    .chain(&tree.dirs)
                    .all(|name| { name != "config.yml" && selected(name) }),
            "not a chat backup"
        );
        Ok(Self {
            root,
            input: Input::Download(stage, tree),
        })
    }

    /// The caller holds the instance and Telegram leases and has drained all writers.
    pub fn restore(self) -> Result<()> {
        let root = self.root;
        let _lock = legacy::operation_lock(&root)?;
        require_clean(&root)?;
        // Hash exactly what the tar reader consumed, before it can publish a plan.
        // Even an outstanding OS handle to staging cannot swap in different bytes.
        crate::restore_from(&root, |payload| {
            let (file, contents) = match self.input {
                Input::Local(file, contents) => (file, contents),
                Input::Download(stage, tree) => {
                    // The transaction creates this empty directory in its own workspace.
                    std::fs::remove_dir(payload)?;
                    paths::rename(&stage.path().join("payload"), payload)?;
                    return Ok(tree);
                }
            };
            let mut stream = DigestReader::new(file.take(contents.length + 1));
            let tree = archive::extract(&mut stream, payload)?;
            ensure!(
                stream.finish() == contents,
                "verified recovery input changed"
            );
            Ok(tree)
        })?;
        // A committed install may have deferred its journal cleanup. This
        // workspace was absent when our transaction started.
        crate::recover(&root)
    }
}
