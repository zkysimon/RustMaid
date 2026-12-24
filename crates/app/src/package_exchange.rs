//! Package documents identify distributions. Uploads contain only verified
//! distribution files. Catalog and archive installs require source matching.
mod archive;
mod artifact;
mod privacy;
#[cfg(test)]
mod tests;

use std::path::Path;

use anyhow::{bail, ensure, Context, Result};
use pagermaid_catalog::{Applied, Catalog};
use pagermaid_user_commands::package_document_stem;

use crate::{local_apt, packages};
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

pub async fn export(root: &Path, catalog: &Catalog, selector: &str) -> Result<Document> {
    let historical = selector
        .strip_prefix("pyro:")
        .or_else(|| selector.strip_prefix("modify:"));
    let lookup = historical.map_or_else(|| selector.to_owned(), |name| format!("legacy:{name}"));
    let package = packages::find(&root.join("plugins"), &lookup)?;
    let name = &package.name;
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

/// CLI-only approval of a distribution file. Chat can only match known offers.
pub(crate) fn explicit_archive(path: &Path) -> Result<local_apt::Offer> {
    let members = read_local_archive(path)?;
    let selected = PythonArtifact::Directory(members);
    selected.validate()?;
    let offer = local_apt::Offer::from_path(path)?;
    ensure!(
        offer.artifact()? == selected,
        "Python archive changed during selection"
    );
    Ok(offer)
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
    filename: &str,
    bytes: &[u8],
) -> Result<local_apt::Offer> {
    let name = archive_name(filename)?;
    let members = read_archive(bytes).await?;
    match match_local_artifact(root, name, PythonArtifact::Directory(members))? {
        Some(offer) => Ok(offer),
        None => bail!("no approved Python distribution for this package"),
    }
}
