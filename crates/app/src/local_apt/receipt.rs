use std::{
    collections::{BTreeMap, BTreeSet},
    io::ErrorKind,
    path::{Path, PathBuf},
};

use anyhow::{ensure, Context, Result};
use cap_fs_ext::MetadataExt;
use cap_std::fs::Dir;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{filename, package_name, read_python_source, transaction::parent_of};
use crate::{
    package_exchange::{PythonArtifact, LIMIT},
    packages::{open_child, open_directory, read_file},
};

const PREFIX: &str = ".rustmaid-python-";
// A receipt can contain 4096 paths of 4096 bytes, and repeat pre-existing
// directory names in the ownership record, in addition to digests and framing.
const MAX_RECEIPT: usize = 36 * 1024 * 1024;

pub(super) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Snapshot {
    File(String),
    Directory(BTreeMap<String, Option<String>>),
}

impl Snapshot {
    pub(super) fn of(artifact: &PythonArtifact) -> Self {
        match artifact {
            PythonArtifact::File(bytes) => Self::File(digest(bytes)),
            PythonArtifact::Directory(members) => Self::Directory(
                members
                    .iter()
                    .map(|(path, bytes)| (path.clone(), bytes.as_deref().map(digest)))
                    .collect(),
            ),
        }
    }

    pub(super) fn directory(&self) -> bool {
        matches!(self, Self::Directory(_))
    }

    fn valid_hashes(&self) -> bool {
        match self {
            Self::File(hash) => valid_hash(hash),
            Self::Directory(members) => members.values().flatten().all(|h| valid_hash(h)),
        }
    }

    pub(super) fn has_directory(&self, path: &str) -> bool {
        matches!(self, Self::Directory(members) if path.is_empty() || members.get(path) == Some(&None))
    }

    pub(super) fn version(&self) -> Result<String> {
        let hash = match self {
            Self::File(hash) => hash.clone(),
            Self::Directory(members) => digest(&serde_json::to_vec(members)?),
        };
        ensure!(
            hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid Python distribution digest"
        );
        Ok(format!("sha256:{}", &hash[..12]))
    }

    pub(super) fn verify(&self, plugins: &Dir, slot: &str) -> Result<PythonArtifact> {
        let mut remaining = LIMIT;
        let mut verified = |dir: &Dir, name: &str, hash: &str| -> Result<Vec<u8>> {
            let bytes = read_file(dir, name, remaining)?;
            ensure!(
                digest(&bytes) == hash,
                "installed Python distribution has local changes"
            );
            remaining -= bytes.len();
            Ok(bytes)
        };
        let hashes = match self {
            Self::File(hash) => return Ok(PythonArtifact::File(verified(plugins, slot, hash)?)),
            Self::Directory(hashes) => hashes,
        };
        let dir = open_child(plugins, slot)?;
        // Validate receipt paths, parent types and portable aliases before following
        // even the first recorded path. A receipt cannot widen the disk read.
        let layout = hashes
            .iter()
            .map(|(p, h)| (p.clone(), h.as_ref().map(|_| Vec::new())))
            .collect();
        let mut artifact = PythonArtifact::Directory(layout);
        artifact.validate()?;
        let PythonArtifact::Directory(members) = &mut artifact else {
            unreachable!()
        };
        for (path, data) in members {
            let (parent, leaf) = parent_of(&dir, path)?;
            if let Some(hash) = &hashes[path] {
                *data = Some(verified(&parent, leaf, hash)?);
            } else {
                open_child(&parent, leaf)?;
            }
        }
        Ok(artifact)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Origin {
    Instance(String),
    Path(PathBuf),
    Archive(PathBuf),
}

impl Origin {
    pub(super) fn local(path: &Path) -> Result<Self> {
        if filename(path)?.ends_with(".tar.gz") && Self::source_is_file(path)? {
            return Ok(Self::Archive(path.to_owned()));
        }
        Ok(Self::Path(path.to_owned()))
    }

    fn source_is_file(path: &Path) -> Result<bool> {
        let parent = open_directory(path.parent().context("missing source parent")?)?;
        Ok(parent.symlink_metadata(filename(path)?)?.is_file())
    }

    pub(super) fn slot(&self) -> Result<&str> {
        match self {
            Self::Instance(slot) => Ok(slot),
            Self::Path(path) => filename(path),
            Self::Archive(path) => {
                let name = filename(path)?
                    .strip_suffix(".tar.gz")
                    .context("invalid local archive name")?;
                crate::packages::valid_name(name)?;
                Ok(name)
            }
        }
    }

    pub(super) fn read(&self, path: &Path) -> Result<PythonArtifact> {
        if filename(path)?.ends_with(".tar.gz") {
            ensure!(
                Self::source_is_file(path)? == matches!(self, Self::Archive(_)),
                "original archive or directory changed kind"
            );
        }
        let artifact = read_python_source(path)?;
        ensure!(
            !matches!(self, Self::Archive(_)) || matches!(artifact, PythonArtifact::Directory(_)),
            "expected a Python directory archive"
        );
        Ok(artifact)
    }

    pub(super) fn selects(&self, root: &Path, source: &Path) -> Result<bool> {
        let expected = self.path(root);
        if expected == source {
            return Ok(true);
        }
        if expected.file_name() != source.file_name() {
            return Ok(false);
        }
        // Different spellings of the same approved entry (e.g. a Windows
        // verbatim prefix) are equivalent. Never follow an aliasing symlink.
        let identity = |path: &Path| -> Result<_> {
            let parent = open_directory(path.parent().context("missing source parent")?)?;
            let meta = parent.dir_metadata()?;
            Ok((meta.dev(), meta.ino()))
        };
        Ok(identity(&expected)? == identity(source)?)
    }

    pub(super) fn path(&self, root: &Path) -> PathBuf {
        match self {
            Self::Instance(slot) => root.join("packages").join(slot),
            Self::Path(path) | Self::Archive(path) => path.clone(),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    pub(super) name: String,
    pub(super) origin: Origin,
    pub(super) snapshot: Snapshot,
    // Pre-existing directories retained across uninstall. The empty path is the package root.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(super) shared: BTreeSet<String>,
}

impl Receipt {
    pub(super) fn key(name: &str) -> String {
        format!("{PREFIX}{}.json", digest(name.as_bytes()))
    }

    pub(super) fn encode(&self) -> Result<Vec<u8>> {
        let bytes = serde_json::to_vec(self)?;
        ensure!(bytes.len() <= MAX_RECEIPT, "Python receipt too large");
        Ok(bytes)
    }

    fn decode(dir: &Dir, key: &str) -> Result<(Self, Vec<u8>)> {
        let bytes = read_file(dir, key, MAX_RECEIPT)?;
        let record: Self =
            serde_json::from_slice(&bytes).context("invalid Python distribution receipt")?;
        match &record.origin {
            Origin::Instance(slot) => ensure!(
                pagermaid_user_commands::is_package_component(slot),
                "invalid instance package origin"
            ),
            Origin::Path(path) | Origin::Archive(path) => {
                ensure!(path.is_absolute(), "expected an absolute local origin")
            }
        }
        let slot = record.origin.slot()?;
        ensure!(
            package_name(slot, record.snapshot.directory())? == record.name
                && Self::key(&record.name) == key
                && record.snapshot.valid_hashes()
                && record
                    .shared
                    .iter()
                    .all(|p| record.snapshot.has_directory(p)),
            "Python receipt has a different package identity"
        );
        Ok((record, bytes))
    }

    pub(super) fn read(dir: &Dir, name: &str) -> Result<Option<(Self, Vec<u8>)>> {
        let key = Self::key(name);
        match dir.symlink_metadata(&key) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
            Ok(_) => Self::decode(dir, &key).map(Some),
        }
    }

    pub(super) fn names(dir: &Dir) -> Result<BTreeSet<String>> {
        let mut names = BTreeSet::new();
        for entry in dir.entries()? {
            let key = entry?.file_name();
            if let Some(key) = key.to_str().filter(|s| {
                s.strip_prefix(PREFIX)
                    .and_then(|key| key.strip_suffix(".json"))
                    .is_some_and(valid_hash)
            }) {
                names.insert(Self::decode(dir, key)?.0.name);
            }
        }
        Ok(names)
    }
}
