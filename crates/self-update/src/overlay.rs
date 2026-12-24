use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
};

#[cfg(unix)]
use std::fs::File;

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    fs as install,
    probe::Info,
    release::{hex, Target, REPOSITORY},
};

const MAX_ENTRIES: usize = 50_000;
const MAX_TREE: u64 = 1024 * 1024 * 1024;
const MAX_FILE: u64 = 256 * 1024 * 1024;

#[derive(Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Receipt {
    schema: u32,
    repository: String,
    commit: String,
    target: String,
    version: String,
    abi: String,
    requirements_sha256: String,
    contents_sha256: String,
}

// The site tree is keyed by its exact slash-separated relative path. Hash the
// sorted record of directories and (size, SHA-256, executable) file entries.
// Timestamps, installation order, and directory enumeration order are immaterial.
type Tree = BTreeMap<String, Option<(u64, String, bool)>>;

fn fingerprint(site: &Path, sync: bool) -> Result<String> {
    install::check_node(site, true)?;
    let mut tree = Tree::new();
    let mut pending = vec![String::new()];
    let mut total = 0;
    let mut buf = vec![0u8; 64 * 1024];
    while let Some(parent) = pending.pop() {
        let directory = site.join(&parent);
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("invalid Python layer path"))?;
            ensure!(
                !name.contains(['\\', ':']) && !name.ends_with(['.', ' ']),
                "invalid Python layer path"
            );
            let relative = if parent.is_empty() {
                name
            } else {
                format!("{parent}/{name}")
            };
            ensure!(
                relative.len() <= 1024 && tree.len() < MAX_ENTRIES,
                "oversized Python layer"
            );
            let path = entry.path();
            let meta = install::metadata(&path)?.context("missing Python layer member")?;
            install::check_node(&path, meta.is_dir())?;
            if meta.is_dir() {
                tree.insert(relative.clone(), None);
                pending.push(relative);
            } else {
                let size = meta.len();
                ensure!(
                    size <= MAX_FILE && size <= MAX_TREE - total,
                    "oversized Python layer file"
                );
                total += size;
                let mut file = OpenOptions::new().read(true).write(sync).open(path)?;
                let mut hash = Sha256::new();
                let mut count = 0;
                loop {
                    let n = file.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    count += n as u64;
                    ensure!(
                        count <= size,
                        "Python layer member grew during verification"
                    );
                    hash.update(&buf[..n]);
                }
                ensure!(count == size, "truncated Python layer member");
                if sync {
                    file.sync_all()?;
                }
                #[cfg(unix)]
                let executable = {
                    use std::os::unix::fs::MetadataExt;
                    meta.mode() & 0o111 != 0
                };
                #[cfg(not(unix))]
                let executable = false;
                tree.insert(
                    relative,
                    Some((size, format!("{:x}", hash.finalize()), executable)),
                );
            }
        }
        #[cfg(unix)]
        if sync {
            File::open(directory)?.sync_all()?;
        }
    }
    ensure!(!tree.is_empty(), "empty Python dependency layer");
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(&tree)?)))
}

impl Receipt {
    fn identity(release: &Path, target: Target, core: &Info) -> Result<Self> {
        let lock = install::read_small(&release.join("legacy/requirements.txt"), 65536)?;
        Ok(Self {
            schema: 1,
            repository: REPOSITORY.into(),
            commit: core.commit.clone(),
            target: target.0.into(),
            version: core.version.clone(),
            abi: target.abi().into(),
            requirements_sha256: format!("{:x}", Sha256::digest(lock)),
            contents_sha256: String::new(),
        })
    }

    pub(crate) fn seal(layer: &Path, release: &Path, target: Target, core: &Info) -> Result<Self> {
        let mut receipt = Self::identity(release, target, core)?;
        receipt.contents_sha256 = fingerprint(&layer.join("site-packages"), true)?;
        let mut file = install::write_new(&layer.join("layer.json"))?;
        serde_json::to_writer(&mut file, &receipt)?;
        file.sync_all()?;
        #[cfg(unix)]
        File::open(layer)?.sync_all()?;
        Ok(receipt)
    }

    fn read(layer: &Path) -> Result<Self> {
        install::check_node(layer, true)?;
        let mut count = 0;
        for entry in fs::read_dir(layer)? {
            let name = entry?.file_name();
            ensure!(
                name == "site-packages" || name == "layer.json",
                "unexpected Python layer member"
            );
            count += 1;
        }
        ensure!(count == 2, "incomplete Python dependency layer");
        serde_json::from_slice(&install::read_small(&layer.join("layer.json"), 4096)?)
            .context("invalid Python layer receipt")
    }

    /// The expected receipt is derived independently from a clean install of
    /// the currently verified official wheels, never from this cached directory.
    pub(crate) fn verify_cache(&self, layer: &Path) -> Result<()> {
        ensure!(
            Self::read(layer)? == *self,
            "cached Python layer does not match the verified wheel installation"
        );
        ensure!(
            fingerprint(&layer.join("site-packages"), false)? == self.contents_sha256,
            "cached Python layer content mismatch"
        );
        Ok(())
    }
}

/// Resolve a managed worker's dependency layer from its executable. Ordinary
/// standalone workers return None. Managed workers must treat errors as fatal.
/// Pass CPython's cache tag, one space, and sysconfig.get_platform(). Insert
/// the result before the venv and suppress bytecode writes into this immutable tree.
pub fn legacy_site_packages(worker_exe: &Path, abi: &str) -> Result<Option<PathBuf>> {
    let Some(bin) = worker_exe
        .parent()
        .filter(|d| d.file_name().is_some_and(|n| n == "bin"))
    else {
        return Ok(None);
    };
    let Some(version) = bin.parent() else {
        return Ok(None);
    };
    let Some(store) = version
        .parent()
        .filter(|d| d.file_name().is_some_and(|n| n == "versions"))
        .and_then(Path::parent)
        .filter(|d| d.file_name().is_some_and(|n| n == ".rustmaid-updates"))
    else {
        return Ok(None);
    };
    let target = Target::host()?;
    ensure!(
        worker_exe == version.join(target.binary(true)),
        "unexpected managed worker executable"
    );
    let commit = version
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| hex(n, 40))
        .context("invalid managed worker commit")?;
    ensure!(abi == target.abi(), "incompatible embedded CPython ABI");
    install::check_trusted_path(worker_exe)?;
    install::check_trusted_path(version)?;
    let core = Info::read(version, target, false)?;
    let legacy = Info::read(version, target, true)?;
    crate::probe::abi(&version.join("legacy"), target)?;
    ensure!(
        core.commit == commit && legacy.commit == commit && core.version == legacy.version,
        "managed Python worker and RustMaid executable identities differ"
    );
    let layer = store.join("python").join(commit);
    install::check_trusted_path(&layer)?;
    let receipt = Receipt::read(&layer)?;
    let mut expected = Receipt::identity(version, target, &core)?;
    let site = layer.join("site-packages");
    expected.contents_sha256 = fingerprint(&site, false)?;
    ensure!(
        receipt == expected,
        "managed Python dependency layer failed verification"
    );
    // CPython embedded in a Windows process may still be subject to MAX_PATH.
    // A canonical local disk path carries the extended-length prefix even when
    // GetModuleFileNameW supplied a short, unprefixed executable path.
    #[cfg(windows)]
    let site = site
        .canonicalize()
        .context("resolve verified Python layer")?;
    Ok(Some(site))
}

pub(crate) fn publish_layer(staged: &Path, target: &Path, receipt: &Receipt) -> Result<()> {
    if let Err(error) = super::publish(staged, target) {
        if install::metadata(target)?.is_none() {
            return Err(error).context("publish private Python dependency layer");
        }
        receipt.verify_cache(target)?;
    }
    #[cfg(unix)]
    File::open(target.parent().context("missing layer parent")?)?.sync_all()?;
    Ok(())
}
