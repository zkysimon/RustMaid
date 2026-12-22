//! Native apt sources are selected by plugin ID. Only a local CLI caller can
//! introduce an explicit source directory or archive. Receipts travel with the installed
//! package through enable/disable, removal, backup and transaction rollback.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use anyhow::{bail, ensure, Context, Result};
use cap_fs_ext::{DirExt, MetadataExt};
use cap_std::fs::{Dir, OpenOptions};
use pagermaid_catalog::{Catalog, NativeRemote};
use pagermaid_wasm::{Metadata, Plugin, COMPONENT_FILE, MANIFEST_FILE};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::packages::{self, inspect_file, open_child, Family};
pub(crate) use crate::packages::{open_directory, read_file};

const PING_MANIFEST: &[u8] = include_bytes!("../../../examples/ping/plugin.toml");
// The checked-in component is built from examples/ping. Source builds do not
// require a wasm target. Release archives carry their own production build.
const PING_COMPONENT: &[u8] = include_bytes!("../../wasm/tests/fixtures/ping.wasm");
const MAX_MANIFEST: usize = 32 * 1024;
const MAX_COMPONENT: usize = 8 * 1024 * 1024;
const RECEIPT: &str = ".rustmaid-apt.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
enum Origin {
    Bundle,
    Instance,
    Directory(PathBuf),
    Archive(PathBuf),
    Feed(String),
}

impl Origin {
    fn local_path(&self) -> Option<&Path> {
        match self {
            Self::Directory(path) | Self::Archive(path) => Some(path),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
enum Location {
    Embedded,
    Directory { path: PathBuf, origin: Origin },
    Archive(PathBuf),
    Remote(Arc<NativeRemote>),
}

#[derive(Clone, Debug)]
pub(crate) struct Offer {
    pub name: String,
    pub version: String,
    pub description: String,
    pub source: String,
    location: Location,
    // Copies of a selected offer must yield the exact bytes previously checked,
    // including across attachment comparison and the subsequent publication.
    verified: Arc<OnceLock<Receipt>>,
    // An explicit byte comparison is a constraint, never proof of a valid guest.
    approved: Option<Arc<Receipt>>,
}

impl Offer {
    /// Explicit local CLI choice. This path is never parsed from a chat selector.
    pub fn from_path(path: &Path) -> Result<Self> {
        let entry = fs::symlink_metadata(path)?;
        if entry.is_dir() {
            let (dir, path) = canonical_directory(path)?;
            return Self::directory(&dir, path.clone(), Origin::Directory(path));
        }
        ensure!(entry.is_file(), "expected a regular native package archive");
        let filename = path
            .file_name()
            .and_then(|name| name.to_str())
            .context("invalid native archive filename")?;
        let id = filename
            .strip_suffix(".tar.gz")
            .context("expected a .tar.gz native package")?;
        valid_id(id)?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        // Resolve only the parent. read_local_archive opens the named file
        // without following links, including on every later update or export.
        let (_, parent) = canonical_directory(parent)?;
        let path = parent.join(filename);
        let (manifest, wasm) = archive_files(&path)?;
        let meta = checked_metadata(&manifest, &wasm)?;
        ensure!(
            meta.id == id,
            "archive filename differs from its native plugin ID"
        );
        let offer = Self {
            description: description(&meta),
            name: meta.id,
            version: meta.version,
            source: "local archive".to_owned(),
            location: Location::Archive(path),
            verified: Default::default(),
            approved: None,
        };
        offer
            .verified
            .get_or_init(|| Receipt::new(&offer, &manifest, &wasm));
        Ok(offer)
    }

    fn directory(dir: &Dir, path: PathBuf, origin: Origin) -> Result<Self> {
        let manifest = read_file(dir, MANIFEST_FILE, MAX_MANIFEST)?;
        // Listing a source reads only metadata. Installation and export validate
        // the complete component, including its identify() export, in files().
        inspect_file(dir, COMPONENT_FILE, MAX_COMPONENT)?;
        let meta = parse_manifest(&manifest)?;
        valid_id(&meta.id)?;
        let source = match &origin {
            Origin::Bundle => "RustMaid distribution",
            Origin::Instance => "instance packages",
            Origin::Directory(_) => "local directory",
            Origin::Archive(_) | Origin::Feed(_) => unreachable!(),
        };
        Ok(Self {
            description: description(&meta),
            name: meta.id,
            version: meta.version,
            source: source.to_owned(),
            location: Location::Directory { path, origin },
            verified: Default::default(),
            approved: None,
        })
    }

    fn embedded() -> Result<Self> {
        static INFO: OnceLock<(String, String)> = OnceLock::new();
        let (name, version) = match INFO.get() {
            Some(info) => info,
            None => {
                let meta = parse_manifest(PING_MANIFEST)?;
                ensure!(meta.id == "ping", "unexpected embedded plugin ID");
                INFO.get_or_init(|| (meta.id, meta.version))
            }
        };
        Ok(Self {
            name: name.clone(),
            version: version.clone(),
            description: "Reply with pong.".into(),
            source: "RustMaid distribution".into(),
            location: Location::Embedded,
            verified: Default::default(),
            approved: None,
        })
    }

    fn remote(row: NativeRemote) -> Result<Self> {
        valid_id(&row.name)?;
        Version::parse(&row.version).context("invalid native catalog version")?;
        Ok(Self {
            name: row.name.clone(),
            version: row.version.clone(),
            description: row.description.clone(),
            source: row.source.clone(),
            location: Location::Remote(Arc::new(row)),
            verified: Default::default(),
            approved: None,
        })
    }

    fn origin(&self) -> Origin {
        match &self.location {
            Location::Embedded => Origin::Bundle,
            Location::Directory { origin, .. } => origin.clone(),
            Location::Archive(path) => Origin::Archive(path.clone()),
            Location::Remote(row) => Origin::Feed(row.source.clone()),
        }
    }

    /// Carry the attachment comparison into stage even if the local source changes.
    /// The actual source must still pass the normal component validation.
    pub(crate) fn pin_files(mut self, manifest: &[u8], wasm: &[u8]) -> Self {
        self.approved = Some(Arc::new(Receipt::new(&self, manifest, wasm)));
        self
    }

    /// Return precisely the two distributable files after checking their size,
    /// manifest and guest identity. No installed directory is recursively read.
    pub(crate) async fn files(&self, catalog: &Catalog) -> Result<(Vec<u8>, Vec<u8>)> {
        let remote = match &self.location {
            Location::Remote(row) => Some(catalog.native_download(row).await?),
            _ => None,
        };
        let offer = self.clone();
        tokio::task::spawn_blocking(move || {
            let (manifest, wasm) = match &offer.location {
                Location::Embedded => (PING_MANIFEST.to_vec(), PING_COMPONENT.to_vec()),
                Location::Directory { path, .. } => {
                    let dir = open_directory(path)?;
                    (
                        read_file(&dir, MANIFEST_FILE, MAX_MANIFEST)?,
                        read_file(&dir, COMPONENT_FILE, MAX_COMPONENT)?,
                    )
                }
                Location::Archive(path) => archive_files(path)?,
                Location::Remote(_) => remote.expect("downloaded remote offer"),
            };
            let receipt = Receipt::new(&offer, &manifest, &wasm);
            ensure!(
                offer
                    .approved
                    .as_deref()
                    .is_none_or(|expected| expected == &receipt),
                "native package differs from the approved attachment"
            );
            if offer.verified.get().is_none() {
                let meta = checked_metadata(&manifest, &wasm)?;
                ensure!(
                    meta.id == offer.name && meta.version == offer.version,
                    "native package identity differs from the selected offer"
                );
            }
            ensure!(
                offer.verified.get_or_init(|| receipt.clone()) == &receipt,
                "native package changed after verification"
            );
            Ok((manifest, wasm))
        })
        .await?
    }
}

fn canonical_directory(path: &Path) -> Result<(Dir, PathBuf)> {
    let dir = open_directory(path)?;
    let path = path.canonicalize()?;
    // Bind the saved absolute name to the directory actually selected,
    // including if an ancestor was renamed during canonicalization.
    let original = dir.dir_metadata()?;
    let pinned = open_directory(&path)?.dir_metadata()?;
    ensure!(
        (original.dev(), original.ino()) == (pinned.dev(), pinned.ino()),
        "local package source changed during discovery"
    );
    Ok((dir, path))
}

fn archive_files(path: &Path) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut members = crate::package_exchange::read_local_archive(path)?;
    ensure!(
        members.len() == 2,
        "native archive must contain only plugin.toml and plugin.wasm"
    );
    let manifest = members
        .remove(MANIFEST_FILE)
        .flatten()
        .context("missing plugin.toml in native archive")?;
    let wasm = members
        .remove(COMPONENT_FILE)
        .flatten()
        .context("missing plugin.wasm in native archive")?;
    Ok((manifest, wasm))
}

fn checked_metadata(manifest: &[u8], wasm: &[u8]) -> Result<Metadata> {
    ensure!(
        manifest.len() <= MAX_MANIFEST && wasm.len() <= MAX_COMPONENT,
        "native package exceeds the package size limit"
    );
    let check = tempfile::tempdir()?;
    fs::write(check.path().join(MANIFEST_FILE), manifest)?;
    fs::write(check.path().join(COMPONENT_FILE), wasm)?;
    Ok(Plugin::load(check.path())?.metadata().clone())
}

fn check_source_boundary(root: &Path, path: &Path) -> Result<()> {
    let source = path.canonicalize()?;
    let plugins = root.join("plugins").canonicalize()?;
    #[cfg(windows)]
    let (source, plugins) = (
        PathBuf::from(source.to_string_lossy().to_lowercase()),
        PathBuf::from(plugins.to_string_lossy().to_lowercase()),
    );
    ensure!(
        !source.starts_with(plugins),
        "installed files cannot be their own package source"
    );
    Ok(())
}

fn description(meta: &Metadata) -> String {
    if meta.commands.is_empty() {
        "RustMaid WebAssembly component".into()
    } else {
        format!("Commands: {}", meta.commands.join(", "))
    }
}

fn parse_manifest(bytes: &[u8]) -> Result<Metadata> {
    // Use the host's schema and API-version checks for listings as well.
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join(MANIFEST_FILE), bytes)?;
    Metadata::load(dir.path())
}

pub(crate) fn is_native_id(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_lowercase)
        && bytes.len() <= 64
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

fn valid_id(name: &str) -> Result<()> {
    packages::valid_name(name)?;
    ensure!(is_native_id(name), "invalid native plugin ID {name:?}");
    Ok(())
}

fn present(dir: &Dir, name: &str) -> io::Result<bool> {
    match dir.symlink_metadata(name) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn bundle_directory() -> Option<PathBuf> {
    // Resolve the launcher's own alias before locating the release examples.
    // Package members below that directory still use no-follow opens.
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    Some(exe.parent()?.parent()?.join("examples"))
}

fn source_package(base: &Path, id: &str, origin: Origin) -> Result<Option<Offer>> {
    let dir = match open_directory(base) {
        Ok(dir) => dir,
        Err(error) if not_found(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    source_entry(&dir, base, id, origin)
}

fn source_entry(parent: &Dir, base: &Path, id: &str, origin: Origin) -> Result<Option<Offer>> {
    let entry = match parent.symlink_metadata(id) {
        Ok(entry) => entry,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if entry.is_file() {
        return Ok(None);
    }
    ensure!(
        entry.is_dir(),
        "unexpected link or special package entry {id:?}"
    );
    let dir = open_child(parent, id)?;
    if !present(&dir, MANIFEST_FILE)? {
        return Ok(None);
    }
    let offer = Offer::directory(&dir, std::path::absolute(base)?.join(id), origin)?;
    ensure!(
        offer.name == id,
        "plugin directory {id:?} differs from its manifest ID"
    );
    Ok(Some(offer))
}

fn not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == ErrorKind::NotFound)
}

fn bundled(id: &str) -> Result<Option<Offer>> {
    bundle_package(bundle_directory().as_deref(), id)
}

fn bundle_package(examples: Option<&Path>, id: &str) -> Result<Option<Offer>> {
    if let Some(directory) = examples {
        if let Some(offer) = source_package(directory, id, Origin::Bundle)? {
            return Ok(Some(offer));
        }
    }
    if id == "ping" {
        return Offer::embedded().map(Some);
    }
    Ok(None)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    name: String,
    version: String,
    origin: Origin,
    manifest_sha256: String,
    component_sha256: String,
}

impl Receipt {
    fn new(offer: &Offer, manifest: &[u8], wasm: &[u8]) -> Self {
        Self {
            name: offer.name.clone(),
            version: offer.version.clone(),
            origin: offer.origin(),
            manifest_sha256: digest(manifest),
            component_sha256: digest(wasm),
        }
    }

    fn matches(&self, metadata: &Metadata, manifest_sha256: &str, component_sha256: &str) -> bool {
        self.name == metadata.id
            && self.version == metadata.version
            && self.manifest_sha256 == manifest_sha256
            && self.component_sha256 == component_sha256
    }

    fn load(dir: &Dir, id: &str) -> Result<Option<Self>> {
        if !present(dir, RECEIPT)? {
            return Ok(None);
        }
        let receipt: Self = serde_json::from_slice(&read_file(dir, RECEIPT, MAX_MANIFEST)?)
            .context("invalid native apt receipt")?;
        ensure!(
            receipt.name == id,
            "native apt receipt belongs to a different plugin"
        );
        Version::parse(&receipt.version)?;
        if let Some(path) = receipt.origin.local_path() {
            ensure!(path.is_absolute(), "invalid saved native package source");
        }
        Ok(Some(receipt))
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

enum Resolution {
    Selected(Offer),
    Remote { source: Option<String> },
    Legacy,
    Unavailable,
}

fn resolve_origin(root: &Path, id: &str, origin: Origin) -> Result<Resolution> {
    let selected = match origin {
        Origin::Bundle => bundled(id)?,
        Origin::Instance => source_package(&root.join("packages"), id, Origin::Instance)?,
        pin @ (Origin::Directory(_) | Origin::Archive(_)) => {
            let path = pin.local_path().expect("local origin");
            let selected = check_source_boundary(root, path).and_then(|()| Offer::from_path(path));
            match selected {
                Ok(offer) => {
                    ensure!(
                        offer.origin() == pin,
                        "installed native package source changed its type or path"
                    );
                    Some(offer)
                }
                Err(error) if not_found(&error) => return Ok(Resolution::Unavailable),
                Err(error) => return Err(error),
            }
        }
        Origin::Feed(source) => {
            return Ok(Resolution::Remote {
                source: Some(source),
            })
        }
    };
    let Some(selected) = selected else {
        return Ok(Resolution::Unavailable);
    };
    ensure!(
        selected.name == id,
        "installed source changed its native plugin ID"
    );
    Ok(Resolution::Selected(selected))
}

fn resolve_local(root: &Path, id: &str, explicit: bool) -> Result<Resolution> {
    let installed = root.join("plugins");
    let selector = if explicit {
        format!("pm:{id}")
    } else {
        id.to_owned()
    };
    match packages::find(&installed, &selector) {
        Ok(p) if p.family == Family::Legacy => return Ok(Resolution::Legacy),
        Ok(p) => {
            if let Some(receipt) = Receipt::load(&open_directory(&p.path)?, id)? {
                return resolve_origin(root, id, receipt.origin);
            }
        }
        Err(e) if e.is::<packages::NotInstalled>() => (),
        Err(e) => return Err(e),
    }
    if let Some(offer) = source_package(&root.join("packages"), id, Origin::Instance)? {
        return Ok(Resolution::Selected(offer));
    }
    if let Some(offer) = bundled(id)? {
        return Ok(Resolution::Selected(offer));
    }
    Ok(Resolution::Remote { source: None })
}

pub(crate) async fn lookup(root: &Path, catalog: &Catalog, name: &str) -> Result<Option<Offer>> {
    let (id, explicit) = match name.split_once(':') {
        Some(("pyro" | "modify" | "legacy", _)) => return Ok(None),
        Some(("pm" | "native", id)) => (id, true),
        Some(_) => bail!("invalid plugin selector {name:?}"),
        None => (name, false),
    };
    packages::valid_name(id)?;
    if !explicit && !is_native_id(id) {
        return Ok(None);
    }
    valid_id(id)?;
    let local_root = root.to_owned();
    let local_id = id.to_owned();
    let local =
        tokio::task::spawn_blocking(move || resolve_local(&local_root, &local_id, explicit))
            .await??;
    let source = match local {
        Resolution::Selected(offer) => return Ok(Some(offer)),
        Resolution::Legacy => return Ok(None),
        Resolution::Unavailable => bail!("installed native package source is unavailable"),
        Resolution::Remote { source } => source,
    };
    let rows = if let Some(source) = &source {
        // A receipt can name a source only while it is configured. Other
        // offline feeds should not block an update from this approved origin.
        ensure!(
            catalog.native_sources().contains(source),
            "installed native catalog source is unavailable"
        );
        catalog.probe_native_source(source).await?
    } else {
        catalog.native_list().await?
    };
    let found = rows.into_iter().find(|p| p.name == id);
    ensure!(
        found.is_some() || source.is_none(),
        "installed native catalog source is unavailable"
    );
    found.map(Offer::remote).transpose()
}

fn collect_directory(
    list: &mut BTreeMap<String, Offer>,
    base: &Path,
    origin: Origin,
) -> Result<()> {
    let dir = match open_directory(base) {
        Ok(dir) => dir,
        Err(error) if not_found(&error) => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in dir.entries()? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|s| is_native_id(s)) else {
            continue;
        };
        if entry.file_type()?.is_dir() {
            valid_id(name)?;
            if let Some(offer) = source_entry(&dir, base, name, origin.clone())? {
                list.insert(name.to_owned(), offer);
            }
        }
    }
    Ok(())
}

/// One offer per native ID, using the installed origin when present. Local
/// sources and release examples are available without any configured feeds.
pub(crate) async fn offers(root: &Path, catalog: &Catalog) -> Result<Vec<Offer>> {
    let root = root.to_owned();
    let (mut local, pinned) = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut list = BTreeMap::new();
        if let Some(examples) = bundle_directory() {
            collect_directory(&mut list, &examples, Origin::Bundle)?;
        }
        if !list.contains_key("ping") {
            list.insert("ping".to_owned(), Offer::embedded()?);
        }
        collect_directory(&mut list, &root.join("packages"), Origin::Instance)?;
        let mut pinned = BTreeMap::new();
        for package in packages::discover(&root.join("plugins"))? {
            if package.family != Family::Native {
                continue;
            }
            if let Some(receipt) = Receipt::load(&open_directory(&package.path)?, &package.name)? {
                let preferred = match resolve_origin(&root, &package.name, receipt.origin)? {
                    Resolution::Selected(offer) => {
                        list.insert(package.name, offer);
                        continue;
                    }
                    Resolution::Remote { source } => source,
                    Resolution::Unavailable => None,
                    Resolution::Legacy => unreachable!("native receipts identify a native source"),
                };
                list.remove(&package.name);
                pinned.insert(package.name, preferred);
            }
        }
        Ok((list, pinned))
    })
    .await??;
    for row in catalog.native_list().await? {
        if !local.contains_key(&row.name)
            && pinned
                .get(&row.name)
                .is_none_or(|s| s.as_ref() == Some(&row.source))
        {
            local.insert(row.name.clone(), Offer::remote(row)?);
        }
    }
    Ok(local.into_values().collect())
}

/// Read the installed distribution without opening its original source. A
/// manual installation has no receipt and can use the caller's source check.
pub(crate) fn installed_files(root: &Path, name: &str) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
    valid_id(name)?;
    let plugins = match open_directory(&root.join("plugins")) {
        Ok(dir) => dir,
        Err(error) if not_found(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let _lock = PUBLICATION.lock().unwrap_or_else(|e| e.into_inner());
    let mut managed = None;
    let disabled = format!("{name}.disabled");
    for slot in [name, disabled.as_str()] {
        if !present(&plugins, slot)? {
            continue;
        }
        let dir = open_child(&plugins, slot)?;
        if let Some(receipt) = Receipt::load(&dir, name)? {
            ensure!(
                managed.is_none(),
                "multiple installed native receipts for {name:?}"
            );
            managed = Some((dir, receipt));
        }
    }
    let Some((dir, receipt)) = managed else {
        return Ok(None);
    };
    // Read only receipt members. Runtime files beside them are private.
    let manifest = read_file(&dir, MANIFEST_FILE, MAX_MANIFEST)?;
    let wasm = read_file(&dir, COMPONENT_FILE, MAX_COMPONENT)?;
    let meta = parse_manifest(&manifest)?;
    ensure!(
        receipt.matches(&meta, &digest(&manifest), &digest(&wasm)),
        "installed native plugin {name:?} differs from its apt receipt"
    );
    Ok(Some((manifest, wasm)))
}

#[derive(Debug, PartialEq, Eq)]
struct Installed {
    slot: String,
    version: String,
    manifest_sha256: String,
    component_sha256: String,
    receipt: Option<Receipt>,
}

impl Installed {
    fn read(plugins: &Dir, id: &str) -> Result<Option<Self>> {
        let disabled = format!("{id}.disabled");
        let slot = match (present(plugins, id)?, present(plugins, &disabled)?) {
            (true, true) => bail!("multiple installed copies of {id:?}"),
            (true, false) => id.to_owned(),
            (false, true) => disabled,
            (false, false) => return Ok(None),
        };
        let dir =
            open_child(plugins, &slot).with_context(|| format!("unsafe destination {slot:?}"))?;
        Self::inspect(&dir, slot, id).map(Some)
    }

    fn inspect(dir: &Dir, slot: String, id: &str) -> Result<Self> {
        for entry in dir.entries()? {
            let name = entry?.file_name();
            ensure!(
                matches!(
                    name.to_str(),
                    Some(MANIFEST_FILE | COMPONENT_FILE | RECEIPT)
                ),
                "refusing to replace {slot:?}: it contains an untracked entry"
            );
        }
        let manifest = read_file(dir, MANIFEST_FILE, MAX_MANIFEST)?;
        let meta = parse_manifest(&manifest)?;
        ensure!(
            meta.id == id,
            "installed directory differs from its plugin ID"
        );
        let manifest_sha256 = digest(&manifest);
        let component_sha256 = digest(&read_file(dir, COMPONENT_FILE, MAX_COMPONENT)?);
        let receipt = Receipt::load(dir, id)?;
        if let Some(receipt) = &receipt {
            ensure!(
                receipt.matches(&meta, &manifest_sha256, &component_sha256),
                "refusing to replace locally modified native plugin {id:?}"
            );
        }
        Ok(Self {
            slot,
            version: meta.version,
            manifest_sha256,
            component_sha256,
            receipt,
        })
    }
}

// Native publications and their undo operations are synchronous. No await
// can detach a filesystem mutation from its caller's generation lock.
static PUBLICATION: Mutex<()> = Mutex::new(());

#[derive(Debug)]
#[must_use = "accept or roll back the native package change"]
pub(crate) struct NativeChange(Option<Publication>);

#[derive(Debug)]
struct Publication {
    plugins: Dir,
    work: cap_tempfile::TempDir,
    slot: String,
    prior: bool,
    receipt: Receipt,
}

impl NativeChange {
    pub fn changed(&self) -> bool {
        self.0.is_some()
    }

    pub fn accept(mut self) {
        self.0.take();
    }

    pub fn rollback(mut self) -> Result<()> {
        self.restore()
    }

    fn restore(&mut self) -> Result<()> {
        let Some(published) = self.0.take() else {
            return Ok(());
        };
        let _lock = PUBLICATION.lock().unwrap_or_else(|e| e.into_inner());
        published.restore()
    }
}

impl Drop for NativeChange {
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            eprintln!("could not restore native plugin: {error:#}");
        }
    }
}

impl Publication {
    fn restore(self) -> Result<()> {
        let mut moved = false;
        let undo = (|| -> Result<()> {
            let installed = Installed::read(&self.plugins, &self.receipt.name)?
                .context("published native package disappeared before rollback")?;
            ensure!(
                installed.slot == self.slot && installed.receipt.as_ref() == Some(&self.receipt),
                "native package changed before rollback"
            );
            self.plugins.rename(&self.slot, &self.work, "rejected")?;
            moved = true;
            let rejected = self.work.open_dir_nofollow("rejected")?;
            ensure!(
                Installed::inspect(&rejected, self.slot.clone(), &self.receipt.name)? == installed,
                "native package changed during rollback"
            );
            drop(rejected);
            if self.prior {
                move_new(&self.work, "previous", &self.plugins, &self.slot)?;
            }
            Ok(())
        })();
        if let Err(error) = undo {
            if moved {
                if let Err(restore) = move_new(&self.work, "rejected", &self.plugins, &self.slot) {
                    self.work.into_dir()?;
                    bail!("{error:#}; could not restore the concurrent package ({restore:#}); retained staging files");
                }
            }
            if self.prior {
                self.work.into_dir()?;
                return Err(error)
                    .context("previous native package retained in the plugins staging directory");
            }
            return Err(error);
        }
        Ok(())
    }
}

fn move_new(source: &Dir, from: &str, target: &Dir, to: &str) -> Result<()> {
    ensure!(!present(target, to)?, "destination {to:?} already exists");
    source
        .rename(from, target, to)
        .with_context(|| format!("publish native package {to:?}"))
}

fn write_new(dir: &Dir, name: &str, bytes: &[u8]) -> Result<()> {
    let mut file = dir.open_with(name, OpenOptions::new().create_new(true).write(true))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Install or upgrade the selected offer. New installs are enabled. Updates
/// require an installed package and keep its current slot and origin.
pub(crate) async fn stage(
    root: &Path,
    catalog: &Catalog,
    offer: &Offer,
    update: bool,
) -> Result<NativeChange> {
    valid_id(&offer.name)?;
    let version = Version::parse(&offer.version)?;
    let id = &offer.name;
    let directory = root.join("plugins");
    let plugins = open_directory(&directory)?;
    let origin = offer.origin();
    if let Some(path) = origin.local_path() {
        check_source_boundary(root, path)?;
    }
    let before = {
        let _lock = PUBLICATION.lock().unwrap_or_else(|e| e.into_inner());
        Installed::read(&plugins, id)?
    };
    ensure!(
        !update || before.is_some(),
        "plugin {id:?} is not installed"
    );
    if let Some(install) = &before {
        if let Some(receipt) = &install.receipt {
            ensure!(
                receipt.origin == origin || (!update && offer.version == install.version),
                "refusing to change the installed native package source"
            );
            let order = version.cmp_precedence(&Version::parse(&install.version)?);
            if update && !order.is_gt() {
                // An attachment or explicit archive may already have approved
                // these bytes. Even a current-version retry must honor that decision.
                if offer.verified.get().is_some() || offer.approved.is_some() {
                    offer.files(catalog).await?;
                }
                return Ok(NativeChange(None));
            }
            ensure!(!order.is_lt(), "refusing to downgrade native plugin {id:?}");
        }
    }

    let (manifest, wasm) = offer.files(catalog).await?;
    let receipt = offer
        .verified
        .get()
        .context("native package was not verified")?
        .clone();
    let _lock = PUBLICATION.lock().unwrap_or_else(|e| e.into_inner());
    ensure!(
        Installed::read(&plugins, id)? == before,
        "installed native package changed during staging"
    );
    if let Some(install) = &before {
        let same = receipt.manifest_sha256 == install.manifest_sha256
            && receipt.component_sha256 == install.component_sha256;
        if install.receipt.is_some() && same {
            // A CLI path and an apt ID can select identical release files.
            // Keep the original receipt, including its update source.
            return Ok(NativeChange(None));
        }
        ensure!(
            same || install.receipt.is_some(),
            "an unmanaged package already owns {id:?}"
        );
        ensure!(
            same || install.version != offer.version,
            "different native package contents claim the same version"
        );
    }

    let work = cap_tempfile::TempDir::new_in(&plugins)?;
    #[cfg(unix)]
    {
        use cap_std::fs::{DirBuilder, DirBuilderExt};
        // Keep the installed source receipt and code private, as with the
        // original local package installer.
        work.create_dir_with("candidate", DirBuilder::new().mode(0o700))?;
    }
    #[cfg(not(unix))]
    work.create_dir("candidate")?;
    {
        let candidate = work.open_dir_nofollow("candidate")?;
        write_new(&candidate, MANIFEST_FILE, &manifest)?;
        write_new(&candidate, COMPONENT_FILE, &wasm)?;
        let record = serde_json::to_vec(&receipt)?;
        ensure!(
            record.len() <= MAX_MANIFEST,
            "package source exceeds the receipt size limit"
        );
        write_new(&candidate, RECEIPT, &record)?;
    }
    let slot = before
        .as_ref()
        .map_or_else(|| id.clone(), |s| s.slot.clone());
    let prior = before.is_some();
    if prior {
        plugins.rename(&slot, &work, "previous")?;
    }
    let publish = (|| -> Result<()> {
        if let Some(expected) = &before {
            // Check the directory actually moved, after preparation and the
            // rename. An out-of-band edit must never disappear with the backup.
            let saved = work.open_dir_nofollow("previous")?;
            ensure!(
                &Installed::inspect(&saved, slot.clone(), id)? == expected,
                "installed native package changed before publication"
            );
        }
        move_new(&work, "candidate", &plugins, &slot)
    })();
    if let Err(error) = publish {
        if prior {
            if let Err(restore) = move_new(&work, "previous", &plugins, &slot) {
                work.into_dir()?;
                bail!("{error:#}; restoring previous native package also failed ({restore:#})");
            }
        }
        return Err(error);
    }
    Ok(NativeChange(Some(Publication {
        plugins,
        work,
        slot,
        prior,
        receipt,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog_admin::Changes;

    fn ping(path: &Path, version: &str) -> Result<(Vec<u8>, Vec<u8>)> {
        fs::create_dir_all(path)?;
        let manifest = std::str::from_utf8(PING_MANIFEST)?
            .replace("0.1.0", version)
            .into_bytes();
        // The bundled guest defines its version as a string in its data section.
        // Keep the encoded data length and component structure exactly the same.
        assert_eq!(version.len(), "0.1.0".len());
        let mut wasm = PING_COMPONENT.to_vec();
        let at = wasm.windows(5).position(|s| s == b"0.1.0").unwrap();
        wasm[at..at + 5].copy_from_slice(version.as_bytes());
        fs::write(path.join(MANIFEST_FILE), &manifest)?;
        fs::write(path.join(COMPONENT_FILE), &wasm)?;
        Ok((manifest, wasm))
    }

    #[tokio::test]
    async fn distribution_files_win_over_the_embedded_fallback() -> Result<()> {
        let instance = tempfile::tempdir()?;
        let catalog = Catalog::new(instance.path())?;
        let examples = instance.path().join("release/examples");
        let fallback = bundle_package(Some(&examples), "ping")?.unwrap();
        assert_eq!(
            fallback.files(&catalog).await?,
            (PING_MANIFEST.to_vec(), PING_COMPONENT.to_vec())
        );

        let packaged = ping(&examples.join("ping"), "0.2.0")?;
        let offer = bundle_package(Some(&examples), "ping")?.unwrap();
        assert_eq!(offer.version, "0.2.0");
        assert_eq!(offer.files(&catalog).await?, packaged);
        assert!(stage(instance.path(), &catalog, &offer, true)
            .await
            .is_err());
        stage(instance.path(), &catalog, &offer, false)
            .await?
            .accept();
        assert_eq!(
            fs::read(instance.path().join("plugins/ping/plugin.wasm"))?,
            packaged.1
        );
        let cli_path = Offer::from_path(&examples.join("ping"))?;
        assert!(!stage(instance.path(), &catalog, &cli_path, false)
            .await?
            .changed());
        Ok(())
    }

    #[tokio::test]
    async fn name_lookup_respects_installed_owners_and_never_fetches_local_matches() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::create_dir(root.join("data"))?;
        // Any native HTTP request in this test would fail.
        fs::write(
            root.join("data/config.yml"),
            "plugin_sources: {native: 'http://127.0.0.1:1/'}\n",
        )?;
        let catalog = Catalog::new(root)?;
        assert!(lookup(root, &catalog, "ping").await?.is_some());
        for name in ["pyro:ping", "modify:ping", "legacy:ping"] {
            assert!(lookup(root, &catalog, name).await?.is_none());
        }
        for name in ["pm:../ping", "con", "pm:Ping", "a/b", "a\\b"] {
            assert!(lookup(root, &catalog, name).await.is_err(), "{name:?}");
        }
        ping(&root.join("packages/ping"), "0.2.0")?;
        assert_eq!(
            lookup(root, &catalog, "ping").await?.unwrap().version,
            "0.2.0"
        );

        fs::write(root.join("plugins/ping.py"), "# historical\n")?;
        assert!(lookup(root, &catalog, "ping").await?.is_none());
        let selected = lookup(root, &catalog, "pm:ping").await?.unwrap();
        stage(root, &catalog, &selected, false).await?.accept();
        assert_eq!(
            lookup(root, &catalog, "ping").await?.unwrap().version,
            "0.2.0"
        );
        assert_eq!(fs::read(root.join("plugins/ping.py"))?, b"# historical\n");
        Ok(())
    }

    #[tokio::test]
    async fn disabled_update_keeps_cli_source_and_rolls_back_exact_bytes_and_receipt() -> Result<()>
    {
        let instance = tempfile::tempdir()?;
        let source = tempfile::tempdir()?;
        let root = instance.path();
        let catalog = Catalog::new(root)?;
        let original = ping(source.path(), "0.1.0")?;
        fs::write(source.path().join("private.txt"), b"private")?;
        fs::write(source.path().join(RECEIPT), b"forged source metadata")?;
        let offer = Offer::from_path(source.path())?;
        stage(root, &catalog, &offer, false).await?.accept();
        let plugins = root.join("plugins");
        assert_eq!(fs::read_dir(plugins.join("ping"))?.count(), 3);
        assert!(!plugins.join("ping/private.txt").exists());
        assert!(!stage(root, &catalog, &offer, false).await?.changed());
        packages::set_enabled(&plugins, "ping", false)?;
        let installed = plugins.join("ping.disabled");
        let receipt = fs::read(installed.join(RECEIPT))?;
        let replacement = ping(source.path(), "0.2.0")?;
        // A new instance source with the same ID must not take over this installation.
        ping(&root.join("packages/ping"), "0.3.0")?;
        let candidate = lookup(root, &catalog, "ping").await?.unwrap();
        assert_eq!(candidate.version, "0.2.0");
        assert_eq!(
            offers(root, &catalog)
                .await?
                .into_iter()
                .find(|o| o.name == "ping")
                .unwrap()
                .version,
            "0.2.0"
        );
        let mut changes = Changes::default();
        changes.push_native(stage(root, &catalog, &candidate, true).await?);
        let rejected = changes
            .activate(|| async {
                assert_eq!(fs::read(installed.join(COMPONENT_FILE))?, replacement.1);
                bail!("reject new generation")
            })
            .await;
        assert!(rejected.is_err());
        assert_eq!(fs::read(installed.join(MANIFEST_FILE))?, original.0);
        assert_eq!(fs::read(installed.join(COMPONENT_FILE))?, original.1);
        assert_eq!(fs::read(installed.join(RECEIPT))?, receipt);
        stage(root, &catalog, &candidate, true).await?.accept();
        assert_eq!(fs::read(installed.join(COMPONENT_FILE))?, replacement.1);
        assert!(!plugins.join("ping").exists());
        assert!(!stage(root, &catalog, &candidate, true).await?.changed());

        fs::remove_file(source.path().join(MANIFEST_FILE))?;
        assert!(lookup(root, &catalog, "ping").await.is_err());
        assert!(offers(root, &catalog)
            .await?
            .iter()
            .all(|o| o.name != "ping"));
        Ok(())
    }

    #[tokio::test]
    async fn installed_files_verify_the_original_release_without_the_source() -> Result<()> {
        let instance = tempfile::tempdir()?;
        let source = tempfile::tempdir()?;
        let root = instance.path();
        let catalog = Catalog::new(root)?;
        let installed = root.join("plugins/ping");
        ping(&installed, "0.1.0")?;
        assert!(installed_files(root, "ping")?.is_none());
        let original = ping(source.path(), "0.1.0")?;
        let offer = Offer::from_path(source.path())?;
        stage(root, &catalog, &offer, false).await?.accept();
        packages::set_enabled(&root.join("plugins"), "ping", false)?;
        let installed = root.join("plugins/ping.disabled");
        fs::write(installed.join("session.log"), b"private runtime data")?;
        ping(source.path(), "0.2.0")?;
        assert_eq!(installed_files(root, "ping")?, Some(original.clone()));
        source.close()?;
        assert_eq!(installed_files(root, "ping")?, Some(original.clone()));

        let record = fs::read(installed.join(RECEIPT))?;
        fs::write(installed.join(RECEIPT), b"broken")?;
        assert!(installed_files(root, "ping").is_err());
        let mut wrong: Receipt = serde_json::from_slice(&record)?;
        wrong.version = "0.9.0".to_owned();
        fs::write(installed.join(RECEIPT), serde_json::to_vec(&wrong)?)?;
        assert!(installed_files(root, "ping").is_err());
        fs::write(installed.join(RECEIPT), &record)?;
        fs::write(installed.join(COMPONENT_FILE), b"modified")?;
        assert!(installed_files(root, "ping").is_err());
        fs::write(installed.join(COMPONENT_FILE), &original.1)?;
        fs::hard_link(installed.join(MANIFEST_FILE), root.join("alias.toml"))?;
        assert!(installed_files(root, "ping").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn verified_attachment_cannot_publish_replacement_bytes_from_the_same_directory(
    ) -> Result<()> {
        let instance = tempfile::tempdir()?;
        let root = instance.path();
        let catalog = Catalog::new(root)?;
        let source = root.join("packages/ping");
        let original = ping(&source, "0.1.0")?;
        let initial = lookup(root, &catalog, "ping").await?.unwrap();
        stage(root, &catalog, &initial, false).await?.accept();
        let installed = root.join("plugins/ping");
        let receipt = fs::read(installed.join(RECEIPT))?;
        let document = crate::package_exchange::export(root, &catalog, "ping").await?;
        let crate::package_exchange::ArchiveOffer::Native(approved) =
            crate::package_exchange::match_archive_document(
                root,
                &catalog,
                &document.filename,
                &document.bytes,
            )
            .await?
        else {
            bail!("expected a native package");
        };
        // Still a valid package with the same ID and version.
        fs::write(
            source.join(MANIFEST_FILE),
            [PING_MANIFEST, b"\n# repacked\n"].concat(),
        )?;
        for update in [false, true] {
            assert!(stage(root, &catalog, &approved, update).await.is_err());
        }
        assert_eq!(fs::read(installed.join(MANIFEST_FILE))?, original.0);
        assert_eq!(fs::read(installed.join(COMPONENT_FILE))?, original.1);
        assert_eq!(fs::read(installed.join(RECEIPT))?, receipt);
        Ok(())
    }

    #[tokio::test]
    async fn local_archive_round_trip_pins_the_file_and_preserves_disabled_updates() -> Result<()> {
        let publisher = tempfile::tempdir()?;
        let sender = Catalog::new(publisher.path())?;
        let incoming = tempfile::tempdir()?;
        let receiver = tempfile::tempdir()?;
        let root = receiver.path();
        let recipient = Catalog::new(root)?;
        let source = publisher.path().join("packages/ping");
        let archive = incoming.path().join("ping.tar.gz");

        let old = ping(&source, "0.2.0")?;
        let published = lookup(publisher.path(), &sender, "ping").await?.unwrap();
        stage(publisher.path(), &sender, &published, false)
            .await?
            .accept();
        let document = crate::package_exchange::export(publisher.path(), &sender, "ping").await?;
        assert_eq!(document.filename, "ping.tar.gz");
        fs::write(&archive, &document.bytes)?;
        // Receiving a document in chat cannot introduce a previously unapproved source.
        assert!(crate::package_exchange::match_native_document(
            root,
            &recipient,
            &document.filename,
            &document.bytes
        )
        .await
        .is_err());
        let wrong_name = incoming.path().join("other.tar.gz");
        fs::copy(&archive, &wrong_name)?;
        assert!(Offer::from_path(&wrong_name).is_err());

        let approved = Offer::from_path(&archive)?;
        assert_eq!(approved.files(&recipient).await?, old);
        stage(root, &recipient, &approved, false).await?.accept();
        packages::set_enabled(&root.join("plugins"), "ping", false)?;
        let disabled = root.join("plugins/ping.disabled");
        let receipt = fs::read(disabled.join(RECEIPT))?;
        assert_eq!(
            serde_json::from_slice::<Receipt>(&receipt)?.origin,
            Origin::Archive(archive.canonicalize()?)
        );
        let new = ping(&source, "0.3.0")?;
        let next = lookup(publisher.path(), &sender, "ping").await?.unwrap();
        stage(publisher.path(), &sender, &next, true)
            .await?
            .accept();
        let document = crate::package_exchange::export(publisher.path(), &sender, "ping").await?;
        fs::write(&archive, &document.bytes)?;
        assert!(stage(root, &recipient, &approved, true).await.is_err());
        let upgrade = lookup(root, &recipient, "ping").await?.unwrap();
        assert_eq!(upgrade.version, "0.3.0");
        stage(root, &recipient, &upgrade, true).await?.rollback()?;
        assert_eq!(fs::read(disabled.join(MANIFEST_FILE))?, old.0);
        assert_eq!(fs::read(disabled.join(COMPONENT_FILE))?, old.1);
        assert_eq!(fs::read(disabled.join(RECEIPT))?, receipt);
        stage(root, &recipient, &upgrade, true).await?.accept();
        assert_eq!(fs::read(disabled.join(MANIFEST_FILE))?, new.0);
        assert_eq!(fs::read(disabled.join(COMPONENT_FILE))?, new.1);
        assert!(!root.join("plugins/ping").exists());
        fs::remove_file(archive)?;
        assert!(lookup(root, &recipient, "ping").await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn rejected_sources_and_unmanaged_edits_leave_installation_untouched() -> Result<()> {
        let instance = tempfile::tempdir()?;
        let root = instance.path();
        let catalog = Catalog::new(root)?;
        let source = root.join("packages/ping");
        ping(&source, "0.1.0")?;
        let offer = lookup(root, &catalog, "ping").await?.unwrap();

        ping(&source, "0.2.0")?;
        assert!(offer.files(&catalog).await.is_err(), "stale index identity");
        fs::write(source.join(MANIFEST_FILE), PING_MANIFEST)?;
        assert!(
            stage(root, &catalog, &offer, false).await.is_err(),
            "guest version differs"
        );
        fs::write(source.join(COMPONENT_FILE), b"\0asm\x01\0\0\0")?;
        assert!(
            stage(root, &catalog, &offer, false).await.is_err(),
            "core module is not a plugin component"
        );
        assert_eq!(fs::read_dir(root.join("plugins"))?.count(), 0);

        ping(&source, "0.1.0")?;
        stage(root, &catalog, &offer, false).await?.accept();
        ping(&source, "0.2.0")?;
        let newer = lookup(root, &catalog, "ping").await?.unwrap();
        let installed = root.join("plugins/ping");
        fs::write(installed.join("notes"), b"user file")?;
        assert!(stage(root, &catalog, &newer, true).await.is_err());
        assert_eq!(fs::read(installed.join("notes"))?, b"user file");
        fs::remove_file(installed.join("notes"))?;
        fs::write(
            installed.join(MANIFEST_FILE),
            [PING_MANIFEST, b"\n# local edit\n"].concat(),
        )?;
        assert!(stage(root, &catalog, &newer, true).await.is_err());
        assert_eq!(fs::read(installed.join(COMPONENT_FILE))?, PING_COMPONENT);
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_mixed_activation_restores_both_families() -> Result<()> {
        let instance = tempfile::tempdir()?;
        let root = instance.path();
        let catalog = Catalog::new(root)?;
        fs::write(root.join("plugins/friend.py"), "# old\n")?;
        let mut changes = Changes::default();
        changes.push(catalog.set_enabled_reversible("friend", false).await?);
        changes.push_native(stage(root, &catalog, &Offer::embedded()?, false).await?);
        let entered = Arc::new(tokio::sync::Notify::new());
        let ack = entered.clone();
        let task = tokio::spawn(async move {
            changes
                .activate(|| async {
                    ack.notify_one();
                    std::future::pending().await
                })
                .await
        });
        entered.notified().await;
        assert!(root.join("plugins/friend.py.disabled").exists());
        assert!(root.join("plugins/ping/plugin.toml").exists());
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(fs::read(root.join("plugins/friend.py"))?, b"# old\n");
        assert_eq!(fs::read_dir(root.join("plugins"))?.count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn rollback_leaves_a_concurrent_user_edit_in_place() -> Result<()> {
        let instance = tempfile::tempdir()?;
        let root = instance.path();
        let catalog = Catalog::new(root)?;
        let pending = stage(root, &catalog, &Offer::embedded()?, false).await?;
        let extra = root.join("plugins/ping/operator.txt");
        fs::write(&extra, b"keep me")?;
        assert!(pending.rollback().is_err());
        assert_eq!(fs::read(extra)?, b"keep me");
        assert_eq!(
            fs::read(root.join("plugins/ping/plugin.wasm"))?,
            PING_COMPONENT
        );
        Ok(())
    }

    #[tokio::test]
    async fn hard_linked_sources_are_rejected_before_export_or_install() -> Result<()> {
        let instance = tempfile::tempdir()?;
        let root = instance.path();
        let catalog = Catalog::new(root)?;
        let package = root.join("packages/ping");
        ping(&package, "0.1.0")?;
        let offer = lookup(root, &catalog, "ping").await?.unwrap();
        fs::hard_link(package.join(COMPONENT_FILE), root.join("other.wasm"))?;
        assert!(offer.files(&catalog).await.is_err());
        assert!(stage(root, &catalog, &offer, false).await.is_err());
        assert!(!root.join("plugins/ping").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn links_at_package_boundaries_cannot_redirect_reads_or_publication() -> Result<()> {
        use std::os::unix::fs::symlink;
        let instance = tempfile::tempdir()?;
        let root = instance.path();
        let catalog = Catalog::new(root)?;
        let external = tempfile::tempdir()?;
        ping(&external.path().join("ping"), "0.1.0")?;
        symlink(external.path(), root.join("packages"))?;
        assert!(lookup(root, &catalog, "ping").await.is_err());
        fs::remove_file(root.join("packages"))?;
        fs::create_dir(root.join("packages"))?;
        symlink(external.path().join("ping"), root.join("packages/ping"))?;
        assert!(lookup(root, &catalog, "ping").await.is_err());

        let offer = Offer::embedded()?;
        symlink(external.path().join("missing"), root.join("plugins/ping"))?;
        assert!(stage(root, &catalog, &offer, false).await.is_err());
        fs::remove_file(root.join("plugins/ping"))?;
        fs::remove_dir(root.join("plugins"))?;
        symlink(external.path(), root.join("plugins"))?;
        assert!(stage(root, &catalog, &offer, false).await.is_err());
        assert_eq!(fs::read_dir(external.path().join("ping"))?.count(), 2);
        Ok(())
    }
}
