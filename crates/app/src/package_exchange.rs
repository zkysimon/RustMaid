//! Package documents identify distributions. Uploads contain only verified
//! distribution files, and installation stages from the selected trusted source.
mod archive;
mod artifact;
mod privacy;
#[cfg(test)]
mod tests;

use std::path::Path;

use anyhow::{bail, ensure, Context, Result};
use pagermaid_catalog::{Applied, Catalog};
use pagermaid_user_commands::package_document_stem;
use pagermaid_wasm::{COMPONENT_FILE, MANIFEST_FILE};

use crate::{
    local_apt, native_apt,
    packages::{self, Family},
};
use artifact::Members;
pub(crate) use artifact::{read_python_source, PythonArtifact};
pub(crate) use privacy::PrivatePackageFile;

pub(crate) const LIMIT: usize = 16 * 1024 * 1024;

pub struct Document {
    pub filename: String,
    pub bytes: Vec<u8>,
}

impl Document {
    fn python_file(name: &str, bytes: Vec<u8>) -> Result<Self> {
        privacy::check_file(&format!("{name}.py"), &bytes)?;
        Self::new(name, ".py", bytes)
    }

    fn native(name: &str, manifest: Vec<u8>, wasm: Vec<u8>) -> Result<Self> {
        let members = Members::from([
            (MANIFEST_FILE.to_owned(), Some(manifest)),
            (COMPONENT_FILE.to_owned(), Some(wasm)),
        ]);
        Self::archive(name, &members)
    }

    fn archive(name: &str, members: &Members) -> Result<Self> {
        for (path, contents) in members {
            if let Some(bytes) = contents {
                privacy::check_file(path, bytes)?;
            }
        }
        Self::new(name, ".tar.gz", archive::pack(members)?)
    }

    fn new(name: &str, suffix: &str, bytes: Vec<u8>) -> Result<Self> {
        let filename = format!("{name}{suffix}");
        ensure!(
            package_document_stem(&filename) == Some(name),
            "invalid package filename"
        );
        ensure!(
            (1..=LIMIT).contains(&bytes.len()),
            "expected a nonempty package of up to 16 MiB"
        );
        Ok(Self { filename, bytes })
    }
}

pub(crate) enum ArchiveOffer {
    Native(native_apt::Offer),
    Python(local_apt::Offer),
}

pub async fn export(root: &Path, catalog: &Catalog, selector: &str) -> Result<Document> {
    let historical = selector
        .strip_prefix("pyro:")
        .or_else(|| selector.strip_prefix("modify:"));
    let lookup = historical.map_or_else(|| selector.to_owned(), |name| format!("legacy:{name}"));
    let package = packages::find(&root.join("plugins"), &lookup)?;
    let name = &package.name;
    if package.family == Family::Native {
        let local_root = root.to_owned();
        let local_name = name.clone();
        let recorded = tokio::task::spawn_blocking(move || {
            native_apt::installed_files(&local_root, &local_name)?
                .map(|(manifest, wasm)| Document::native(&local_name, manifest, wasm))
                .transpose()
        })
        .await??;
        if let Some(document) = recorded {
            return Ok(document);
        }
        // Historical manual installs without a receipt still need a configured
        // source that supplies exactly the installed manifest and component.
        let offer = approved_native(root, catalog, name).await?;
        let (manifest, wasm) = offer.files(catalog).await?;
        return tokio::task::spawn_blocking(move || {
            let dir = packages::open_directory(&package.path)?;
            ensure!(
                packages::read_file(&dir, MANIFEST_FILE, manifest.len())? == manifest
                    && packages::read_file(&dir, COMPONENT_FILE, wasm.len())? == wasm,
                "installed native files differ from the approved distribution"
            );
            Document::native(&package.name, manifest, wasm)
        })
        .await?;
    }

    // A locally installed .py may have its own distribution receipt. Always
    // consult it first, including when the caller supplied a historical prefix.
    let local_root = root.to_owned();
    let local_name = name.clone();
    let is_historical = historical.is_some();
    let local = tokio::task::spawn_blocking(move || {
        let Some(distribution) = local_apt::installed_artifact(&local_root, &local_name)? else {
            return Ok(None);
        };
        ensure!(
            !is_historical
                && !pagermaid_catalog::local_versions(&local_root)?.contains_key(&local_name),
            "conflicting selector or catalog record for the local Python distribution"
        );
        distribution.validate()?;
        let document = match distribution {
            PythonArtifact::File(bytes) => Document::python_file(&local_name, bytes)?,
            PythonArtifact::Directory(members) => Document::archive(&local_name, &members)?,
        };
        Ok::<_, anyhow::Error>(Some(document))
    })
    .await??;
    if let Some(document) = local {
        return Ok(document);
    }
    ensure!(
        package.path.is_file(),
        "Python directory package has no approved distribution"
    );
    let (plugin, bytes) = catalog
        .installed_file(selector.strip_prefix("legacy:").unwrap_or(selector))
        .await?;
    Document::python_file(&plugin.name, bytes)
}

async fn read_archive(bytes: &[u8]) -> Result<Members> {
    ensure!(
        (1..=LIMIT).contains(&bytes.len()),
        "expected a package document of up to 16 MiB"
    );
    let bytes = bytes.to_vec();
    tokio::task::spawn_blocking(move || archive::unpack(&bytes)).await?
}

fn archive_name(filename: &str) -> Result<&str> {
    ensure!(
        filename.ends_with(".tar.gz"),
        "expected a .tar.gz package document"
    );
    package_document_stem(filename).context("invalid package filename")
}

/// Open an archive explicitly selected by a local owner. No member is extracted.
pub(crate) fn read_local_archive(path: &Path) -> Result<Members> {
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid package filename")?;
    archive_name(filename)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let directory = packages::open_directory(parent)?;
    archive::unpack(&packages::read_file(&directory, filename, LIMIT)?)
}

fn native_files(members: &Members) -> Result<(&[u8], &[u8])> {
    ensure!(
        members.len() == 2,
        "native package must contain only plugin.toml and plugin.wasm"
    );
    let manifest = members
        .get(MANIFEST_FILE)
        .and_then(Option::as_deref)
        .context("missing plugin.toml")?;
    let wasm = members
        .get(COMPONENT_FILE)
        .and_then(Option::as_deref)
        .context("missing plugin.wasm")?;
    Ok((manifest, wasm))
}

/// CLI-only approval of a distribution file. Chat can only match known offers.
pub(crate) fn explicit_archive(path: &Path) -> Result<ArchiveOffer> {
    let members = read_local_archive(path)?;
    if members.contains_key(MANIFEST_FILE) {
        let (manifest, wasm) = native_files(&members)?;
        let offer = native_apt::Offer::from_path(path)?;
        return Ok(ArchiveOffer::Native(offer.pin_files(manifest, wasm)));
    }
    let selected = PythonArtifact::Directory(members);
    selected.validate()?;
    let offer = local_apt::Offer::from_path(path)?;
    ensure!(
        offer.artifact()? == selected,
        "Python archive changed during selection"
    );
    Ok(ArchiveOffer::Python(offer))
}

async fn approved_native(root: &Path, catalog: &Catalog, name: &str) -> Result<native_apt::Offer> {
    native_apt::lookup(root, catalog, &format!("pm:{name}"))
        .await?
        .context("no approved native distribution for this package")
}

async fn match_native_members(
    root: &Path,
    catalog: &Catalog,
    name: &str,
    members: Members,
) -> Result<native_apt::Offer> {
    let (manifest, wasm) = native_files(&members)?;
    let offer = approved_native(root, catalog, name).await?;
    let (approved_manifest, approved_wasm) = offer.files(catalog).await?;
    ensure!(
        manifest == approved_manifest.as_slice() && wasm == approved_wasm.as_slice(),
        "package document differs from the approved native distribution"
    );
    Ok(offer.pin_files(&approved_manifest, &approved_wasm))
}

#[cfg(test)]
pub async fn match_native_document(
    root: &Path,
    catalog: &Catalog,
    filename: &str,
    bytes: &[u8],
) -> Result<native_apt::Offer> {
    let name = archive_name(filename)?;
    match_native_members(root, catalog, name, read_archive(bytes).await?).await
}

fn match_local_artifact(
    root: &Path,
    name: &str,
    document: PythonArtifact,
) -> Result<Option<local_apt::Offer>> {
    document.validate()?;
    let managed = local_apt::managed_names(root)?.contains(name);
    if pagermaid_catalog::local_versions(root)?.contains_key(name) {
        ensure!(!managed, "conflicting Python installation records");
        // A newly configured local source cannot take ownership of an HTTP installation.
        return Ok(None);
    }
    let Some(offer) = local_apt::lookup(root, name)? else {
        ensure!(
            !managed,
            "original local Python distribution is unavailable"
        );
        return Ok(None);
    };
    ensure!(
        offer.artifact()? == document,
        "package document differs from the approved Python distribution"
    );
    Ok(Some(offer))
}

/// Local .py documents are checked against the same approved source used by
/// local apt. With no local source the caller can use Catalog::install_matching_document.
pub(crate) fn match_local_document(
    root: &Path,
    filename: &str,
    bytes: &[u8],
) -> Result<Option<local_apt::Offer>> {
    let name = package_document_stem(filename).context("invalid package filename")?;
    ensure!(
        (1..=LIMIT).contains(&bytes.len()),
        "expected a package document of up to 16 MiB"
    );
    let document = if filename.ends_with(".py") {
        PythonArtifact::File(bytes.to_vec())
    } else {
        PythonArtifact::Directory(archive::unpack(bytes)?)
    };
    match_local_artifact(root, name, document)
}

/// No configured source supplied these bytes; this is not installation or
/// activation authorization. Retain the original diagnostics for local logs.
#[derive(Debug)]
pub(crate) struct UnapprovedCatalogDocument(anyhow::Error);

impl std::fmt::Display for UnapprovedCatalogDocument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no configured source verified the Python attachment")
    }
}

impl std::error::Error for UnapprovedCatalogDocument {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

/// Match an installed historical origin first. For a new installation, try the
/// configured HTTP sources in order and pin the first matching distribution.
pub(crate) async fn install_catalog_document(
    root: &Path,
    catalog: &Catalog,
    filename: &str,
    bytes: &[u8],
) -> Result<Applied> {
    ensure!(
        filename.ends_with(".py"),
        "expected a historical .py attachment"
    );
    let name = package_document_stem(filename).context("invalid package filename")?;
    ensure!(
        (1..=LIMIT).contains(&bytes.len()),
        "expected a nonempty package of up to 16 MiB"
    );
    ensure!(
        !local_apt::managed_names(root)?.contains(name),
        "a local distribution owns this package"
    );
    match packages::find(&root.join("plugins"), &format!("legacy:{name}")) {
        Ok(package) => {
            ensure!(
                package.path.is_file(),
                "a Python directory already owns this package name"
            );
            let (installed, previous) = catalog.installed_file(name).await?;
            if installed.installed || installed.origin.as_ref().is_some_and(|o| o.url.is_some()) {
                return catalog.install_matching_document(name, bytes).await;
            }
            ensure!(
                previous == bytes,
                "refusing to replace an untracked Python file"
            );
        }
        Err(e) if e.is::<packages::NotInstalled>() => (),
        Err(e) => return Err(e),
    }
    if pagermaid_catalog::local_versions(root)?.contains_key(name) {
        return catalog.install_matching_document(name, bytes).await;
    }
    // An index can carry several same-named distributions, including multiple
    // mirrors for the same SDK. Record precisely the source whose bytes match.
    let mut first_error = None;
    for source in catalog.sources() {
        let source = source.clone();
        let root = root.to_owned();
        let candidate =
            tokio::task::spawn_blocking(move || Catalog::with_sources(root, vec![source]))
                .await??;
        match candidate.install_matching_document(name, bytes).await {
            Ok(applied) => return Ok(applied),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    Err(UnapprovedCatalogDocument(
        first_error.unwrap_or_else(|| anyhow::anyhow!("no approved source for this package")),
    )
    .into())
}

/// Shared by chat and CLI. Only the offer returned by this comparison is staged.
pub(crate) async fn match_archive_document(
    root: &Path,
    catalog: &Catalog,
    filename: &str,
    bytes: &[u8],
) -> Result<ArchiveOffer> {
    let name = archive_name(filename)?;
    let members = read_archive(bytes).await?;
    if members.contains_key(MANIFEST_FILE) {
        return match_native_members(root, catalog, name, members)
            .await
            .map(ArchiveOffer::Native);
    }
    match match_local_artifact(root, name, PythonArtifact::Directory(members))? {
        Some(offer) => Ok(ArchiveOffer::Python(offer)),
        None => bail!("no approved Python distribution for this package"),
    }
}
