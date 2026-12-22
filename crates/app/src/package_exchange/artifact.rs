use std::{
    collections::{BTreeMap, BTreeSet},
    io::ErrorKind,
    path::Path,
};

use anyhow::{ensure, Context, Result};
use cap_std::fs::Dir;
use pagermaid_user_commands::is_package_component;
use unicode_normalization::UnicodeNormalization;

use super::LIMIT;
use crate::packages::{open_child, open_directory, read_file};

pub(crate) type Members = BTreeMap<String, Option<Vec<u8>>>;
pub(super) const MAX_MEMBERS: usize = 4096;
pub(super) const MAX_PATH: usize = 4096;

/// Only distribution files and directories. An empty file is distinct from a
/// directory. Neither the local source path nor runtime data is serialized on the wire.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PythonArtifact {
    File(Vec<u8>),
    Directory(Members),
}

pub(super) fn validate_path(path: &str) -> Result<()> {
    ensure!(
        path.len() <= MAX_PATH
            && path.split('/').count() <= 64
            && path.split('/').all(is_package_component),
        "invalid package member path"
    );
    Ok(())
}

pub(super) fn validate_members(members: &Members) -> Result<()> {
    ensure!(members.len() <= MAX_MEMBERS, "too many package members");
    let mut identities = BTreeSet::new();
    let mut remaining = LIMIT;
    for (name, bytes) in members {
        validate_path(name)?;
        let identity = name
            .nfd()
            .flat_map(char::to_uppercase)
            .nfd()
            .collect::<String>();
        ensure!(
            identities.insert(identity),
            "ambiguous package member names"
        );
        if let Some((parent, _)) = name.rsplit_once('/') {
            ensure!(
                members.get(parent) == Some(&None),
                "invalid package member parent"
            );
        }
        if let Some(bytes) = bytes {
            remaining = remaining
                .checked_sub(bytes.len())
                .context("package exceeds 16 MiB")?;
        }
    }
    Ok(())
}

impl PythonArtifact {
    pub(crate) fn validate(&self) -> Result<()> {
        match self {
            Self::File(bytes) => ensure!(bytes.len() <= LIMIT, "package exceeds 16 MiB"),
            Self::Directory(members) => {
                validate_members(members)?;
                ensure!(
                    members.get("__init__.py").is_some_and(Option::is_some),
                    "Python package needs __init__.py"
                );
                ensure!(
                    !members
                        .keys()
                        .any(|path| path.eq_ignore_ascii_case("plugin.toml")),
                    "ambiguous package kind"
                );
            }
        }
        Ok(())
    }
}

/// Read a caller-approved distribution. Walk relative to open directory handles,
/// refuse links and special files, and bound the *sum* of the original file sizes.
/// An installed plugin directory must never be supplied here to build an upload.
pub(crate) fn read_python_source(path: &Path) -> Result<PythonArtifact> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid Python source name")?;
    ensure!(is_package_component(name), "invalid Python source name");
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = open_directory(parent)?;
    let meta = parent.symlink_metadata(name)?;
    let artifact = if meta.is_dir() {
        let mut members = Members::new();
        let directory = open_child(&parent, name)?;
        ensure!(
            directory.symlink_metadata("__init__.py")?.is_file(),
            "Python package needs a regular __init__.py"
        );
        ensure!(
            matches!(directory.symlink_metadata("plugin.toml"), Err(e) if e.kind() == ErrorKind::NotFound),
            "ambiguous package kind"
        );
        let mut remaining = LIMIT;
        read_directory(&directory, "", &mut members, &mut remaining)?;
        PythonArtifact::Directory(members)
    } else if name.ends_with(".tar.gz") {
        PythonArtifact::Directory(super::read_local_archive(path)?)
    } else {
        let stem = name
            .strip_suffix(".disabled")
            .unwrap_or(name)
            .strip_suffix(".py")
            .context("expected a .py file")?;
        ensure!(
            !stem.ends_with("__init__"),
            "package initializers are not standalone plugins"
        );
        PythonArtifact::File(read_file(&parent, name, LIMIT)?)
    };
    artifact.validate()?;
    Ok(artifact)
}

fn read_directory(
    dir: &Dir,
    prefix: &str,
    members: &mut Members,
    remaining: &mut usize,
) -> Result<()> {
    for entry in dir.entries()? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("package member is not UTF-8"))?;
        if name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case("__pycache__") {
            continue;
        }
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        validate_path(&path)?;
        ensure!(members.len() < MAX_MEMBERS, "too many package members");
        if entry.file_type()?.is_dir() {
            let child = open_child(dir, &name)?;
            members.insert(path.clone(), None);
            read_directory(&child, &path, members, remaining)?;
        } else {
            let bytes = read_file(dir, &name, *remaining)?;
            *remaining -= bytes.len();
            members.insert(path, Some(bytes));
        }
    }
    Ok(())
}
