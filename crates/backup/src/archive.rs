use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File, Metadata},
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    rc::Rc,
    time::UNIX_EPOCH,
};

use anyhow::{ensure, Context, Result};
use flate2::{read::MultiGzDecoder, write::GzEncoder, Compression};
use tar::{Archive, Builder, EntryType, Header};

use crate::paths;

pub(crate) const MAX_ENTRIES: usize = 100_000;
pub(crate) const MAX_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const MAX_METADATA: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Attributes {
    pub(crate) mode: u32,
    pub(crate) mtime: u64,
}

impl Attributes {
    pub(crate) fn from_metadata(meta: &Metadata) -> Self {
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o777
        };
        #[cfg(not(unix))]
        let mode = if meta.permissions().readonly() {
            0o400
        } else {
            0o600
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        Self { mode, mtime }
    }
}

#[derive(Default)]
pub(crate) struct Tree {
    pub(crate) files: BTreeMap<String, Attributes>,
    pub(crate) dirs: BTreeSet<String>,
    pub(crate) scope: paths::Scope,
    spellings: HashMap<String, String>,
}

impl Tree {
    pub(crate) fn new(scope: paths::Scope) -> Self {
        Self {
            scope,
            ..Self::default()
        }
    }

    fn spelling(&mut self, name: &str) -> Result<()> {
        let previous = self
            .spellings
            .entry(paths::identity(name))
            .or_insert_with(|| name.to_owned());
        ensure!(
            previous == name,
            "ambiguous archive names {previous:?} and {name:?}"
        );
        ensure!(self.spellings.len() <= MAX_ENTRIES, "too many backup paths");
        Ok(())
    }

    pub(crate) fn add(&mut self, name: &str, attributes: Option<Attributes>) -> Result<()> {
        self.scope.validate(name, attributes.is_none())?;
        for (index, _) in name.match_indices('/') {
            let dir = &name[..index];
            self.spelling(dir)?;
            ensure!(
                !self.files.contains_key(dir),
                "file used as a directory: {dir:?}"
            );
            self.dirs.insert(dir.to_owned());
        }
        self.spelling(name)?;
        if let Some(attrs) = attributes {
            ensure!(
                !self.dirs.contains(name) && self.files.insert(name.to_owned(), attrs).is_none(),
                "conflicting backup member: {name:?}"
            );
        } else {
            ensure!(
                !self.files.contains_key(name),
                "conflicting backup directory: {name:?}"
            );
            self.dirs.insert(name.to_owned());
        }
        Ok(())
    }

    pub(crate) fn check_spelling(&self, name: &str) -> Result<()> {
        if let Some(actual) = self.spellings.get(&paths::identity(name)) {
            ensure!(
                actual == name,
                "ambiguous backup paths {actual:?} and {name:?}"
            );
        }
        Ok(())
    }
}

pub(crate) fn inventory(root: &Path) -> Result<Tree> {
    let mut tree = Tree::default();
    let mut pending = Vec::from([
        "config.yml".to_owned(),
        "data".to_owned(),
        "plugins".to_owned(),
    ]);
    inventory_roots(&mut tree, &mut pending, |name| Ok(root.join(name)), true)?;
    ensure!(
        !tree.files.is_empty() || !tree.dirs.is_empty(),
        "no backup members in the selected instance"
    );
    Ok(tree)
}

pub(crate) fn inventory_roots(
    tree: &mut Tree,
    pending: &mut Vec<String>,
    mut resolve: impl FnMut(&str) -> Result<PathBuf>,
    optional_roots: bool,
) -> Result<()> {
    while let Some(name) = pending.pop() {
        let path = resolve(&name)?;
        let Some(meta) = paths::metadata(&path)? else {
            if optional_roots && !name.contains('/') {
                continue;
            }
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing archive source: {name:?}"),
            )
            .into());
        };
        if paths::live_file(&name) {
            ensure!(meta.is_file(), "process file used as a directory");
            continue;
        }
        tree.add(
            &name,
            (!meta.is_dir()).then(|| Attributes::from_metadata(&meta)),
        )?;
        if meta.is_dir() {
            for entry in fs::read_dir(path)? {
                let child = entry?
                    .file_name()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("backup path is not UTF-8"))?;
                pending.push(format!("{name}/{child}"));
                ensure!(pending.len() <= MAX_ENTRIES, "too many backup paths");
            }
        }
    }
    Ok(())
}

pub(crate) fn write(
    root: &Path,
    tree: &Tree,
    snapshots: &BTreeMap<String, PathBuf>,
    output: impl Write,
) -> Result<()> {
    let mut builder = Builder::new(GzEncoder::new(output, Compression::default()));
    for dir in &tree.dirs {
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Directory);
        header.set_size(0);
        header.set_mode(0o700);
        header.set_mtime(0);
        builder.append_data(&mut header, dir, io::empty())?;
    }
    let mut total = 0;
    for (name, attrs) in &tree.files {
        let path = snapshots
            .get(name)
            .cloned()
            .unwrap_or_else(|| root.join(name));
        let file = File::open(&path).with_context(|| format!("archive {name:?}"))?;
        let size = file.metadata()?.len();
        ensure!(
            size <= MAX_BYTES - total,
            "backup exceeds the unpacked size limit"
        );
        total += size;
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Regular);
        header.set_size(size);
        header.set_mode(attrs.mode);
        header.set_mtime(attrs.mtime);
        let mut exact = file.take(size);
        builder.append_data(&mut header, name, &mut exact)?;
        ensure!(exact.limit() == 0, "file changed during backup: {name:?}");
    }
    builder.into_inner()?.finish()?.flush()?;
    Ok(())
}

// tar handles Python PAX headers and GNU long names. It collects extension
// records before yielding an entry, so bound those reads separately from the
// large file bodies which we stream directly to disk.
struct Limited<R> {
    reader: R,
    remaining: Rc<Cell<u64>>,
}

impl<R: Read> Read for Limited<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = self.remaining.get();
        if remaining == 0 && !buf.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized tar metadata",
            ));
        }
        let limit = (buf.len() as u64).min(remaining) as usize;
        let n = self.reader.read(&mut buf[..limit])?;
        self.remaining.set(remaining - n as u64);
        Ok(n)
    }
}

pub(crate) fn extract(file: impl Read, payload: &Path) -> Result<Tree> {
    extract_for(file, payload, paths::Scope::Instance)
}

pub(crate) fn extract_for(file: impl Read, payload: &Path, scope: paths::Scope) -> Result<Tree> {
    let remaining = Rc::new(Cell::new(MAX_METADATA));
    let mut archive = Archive::new(Limited {
        reader: MultiGzDecoder::new(BufReader::new(file)),
        remaining: remaining.clone(),
    });
    let mut tree = Tree::new(scope);
    let mut total = 0;
    let mut count = 0;
    let mut hard_links = BTreeMap::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        count += 1;
        ensure!(count <= MAX_ENTRIES, "too many archive entries");
        let kind = entry.header().entry_type();
        ensure!(
            kind.is_dir() || kind.is_file() || kind.is_hard_link(),
            "unsupported archive member type"
        );
        let bytes = entry.path_bytes();
        let raw = std::str::from_utf8(&bytes).context("archive path is not UTF-8")?;
        let name = if kind.is_dir() {
            raw.strip_suffix('/').unwrap_or(raw)
        } else {
            raw
        }
        .to_owned();
        scope.validate(&name, kind.is_dir())?;
        let size = entry.size();
        ensure!(
            size <= MAX_BYTES - total,
            "backup exceeds the unpacked size limit"
        );
        total += size;
        remaining.set(size);
        if paths::live_file(&name) {
            ensure!(kind.is_file(), "invalid archived process file");
            ensure!(
                io::copy(&mut entry, &mut io::sink())? == size,
                "truncated process file"
            );
        } else if kind.is_dir() {
            ensure!(size == 0, "nonempty directory record");
            tree.add(&name, None)?;
            fs::create_dir_all(payload.join(&name))?;
        } else {
            let attrs = Attributes {
                mode: entry.header().mode()? & 0o777,
                mtime: entry.header().mtime()?,
            };
            tree.add(&name, Some(attrs))?;
            let path = payload.join(&name);
            fs::create_dir_all(path.parent().context("missing extraction directory")?)?;
            if kind.is_hard_link() {
                ensure!(
                    size == 0 && (scope == paths::Scope::Assets || name != "config.yml"),
                    "invalid archived hard link"
                );
                let link = entry
                    .link_name_bytes()
                    .context("missing hard link target")?;
                let target = std::str::from_utf8(&link).context("hard link target is not UTF-8")?;
                scope.validate(target, false)?;
                ensure!(
                    !paths::live_file(target),
                    "hard link targets a process file"
                );
                hard_links.insert(name, target.to_owned());
            } else {
                let mut destination = paths::private_file(&path)?;
                ensure!(
                    io::copy(&mut entry, &mut destination)? == size,
                    "truncated archive member: {name:?}"
                );
            }
        }
        remaining.set(MAX_METADATA);
    }
    ensure!(
        count != 0 || scope == paths::Scope::Assets,
        "empty backup archive"
    );

    // entries() stops at the first zero block. Read the second block and
    // padding through EOF so gzip verifies the CRC and uncompressed length.
    let mut stream = archive.into_inner().reader;
    let mut trailing = 0;
    let mut block = [0; 8192];
    loop {
        let n = stream.read(&mut block)?;
        if n == 0 {
            break;
        }
        trailing += n as u64;
        ensure!(
            trailing <= MAX_METADATA && block[..n].iter().all(|b| *b == 0),
            "unexpected data after tar end marker"
        );
    }
    ensure!(
        trailing >= 512 && trailing % 512 == 0,
        "missing tar end marker or truncated padding"
    );

    // Python tarfile may encode two names for one inode. Materialize only
    // direct references to regular files from this archive, never live files.
    for (name, target) in &hard_links {
        ensure!(!hard_links.contains_key(target), "archived hard link chain");
        let attrs = *tree
            .files
            .get(target)
            .context("hard link target missing from archive")?;
        let mut input = File::open(payload.join(target))?;
        let size = input.metadata()?.len();
        ensure!(
            size <= MAX_BYTES - total,
            "expanded hard links exceed size limit"
        );
        total += size;
        io::copy(&mut input, &mut paths::private_file(&payload.join(name))?)?;
        tree.files.insert(name.clone(), attrs);
    }
    Ok(tree)
}
