use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, BufReader, Read, Write},
    path::Path,
};

use anyhow::{bail, ensure, Context, Result};
use flate2::read::MultiGzDecoder;
use sha2::{Digest, Sha256};
use tar::Archive;

use crate::{fs as install, release::Target};

const MAX_FILE: u64 = 256 * 1024 * 1024;
const MAX_TOTAL: u64 = 512 * 1024 * 1024;
const MAX_ENTRIES: usize = 512;

const DOCS: &[&str] = &[
    "BUILD-INFO.txt",
    "RELEASE-INFO.json",
    "LICENSE",
    "NOTICE.md",
    "LICENSES/PagerMaid-Modify.txt",
    "LICENSES/PagerMaid-Pyro.txt",
    "LICENSES/Rust-dependencies.txt",
];
const OPTIONAL: &[&str] = &[
    "LICENSES/COPYRIGHT",
    "LICENSES/COPYRIGHT.html",
    "LICENSES/COPYRIGHT-library.html",
];
const CORE: &[&str] = &[
    "examples/ping/plugin.toml",
    "examples/ping/plugin.wasm",
    "INSTALL.md",
    "utils/configure.sh",
    "utils/install.sh",
    "utils/install-common.sh",
    "utils/docker.md",
];
const LEGACY: &[&str] = &[
    "PYTHON-ABI.txt",
    "SDK-NOTICES.md",
    "requirements.txt",
    "sources.txt",
];

fn directory(name: &str, legacy: bool) -> bool {
    matches!(name, "." | "bin")
        || if legacy {
            matches!(name, "legacy" | "legacy/LICENSES" | "legacy/wheels")
        } else {
            matches!(name, "examples" | "examples/ping" | "utils" | "LICENSES")
        }
}

pub(crate) fn wheel(name: &str) -> Option<(&str, &str)> {
    let stem = name.strip_suffix(".whl")?;
    if name.len() > 200
        || !stem
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.+".contains(&c))
    {
        return None;
    }
    let parts: Vec<_> = stem.split('-').collect();
    if !(5..=6).contains(&parts.len())
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.as_bytes()[0].is_ascii_alphanumeric())
    {
        return None;
    }
    let device = name.split('.').next()?.to_ascii_uppercase();
    if matches!(device.as_str(), "AUX" | "CON" | "NUL" | "PRN")
        || (device.len() == 4
            && (device.starts_with("COM") || device.starts_with("LPT"))
            && device.as_bytes()[3].is_ascii_digit())
    {
        return None;
    }
    Some((parts[0], parts[1]))
}

fn allowed(name: &str, legacy: bool, target: Target) -> bool {
    if name == target.binary(legacy) {
        return true;
    }
    let doc = if legacy {
        let Some(doc) = name.strip_prefix("legacy/") else {
            return false;
        };
        if let Some(file) = doc.strip_prefix("wheels/") {
            return wheel(file).is_some();
        }
        if LEGACY.contains(&doc) {
            return true;
        }
        doc
    } else {
        if CORE.contains(&name) {
            return true;
        }
        name
    };
    DOCS.contains(&doc) || OPTIONAL.contains(&doc)
}

#[cfg(unix)]
fn executable(name: &str) -> bool {
    name.starts_with("bin/") || matches!(name, "utils/install.sh" | "utils/configure.sh")
}

fn create_dirs(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o755);
    }
    builder.create(path)
}

#[derive(Default)]
pub(crate) struct Inventory {
    pub(crate) files: BTreeMap<String, Member>,
    dirs: BTreeSet<String>,
}

pub(crate) struct Member {
    pub(crate) size: u64,
    pub(crate) hash: String,
}

fn copy_hash(mut reader: impl Read, mut out: impl Write, length: u64) -> Result<String> {
    let mut hash = Sha256::new();
    let mut buf = [0u8; 65536];
    let mut total = 0;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        ensure!(total <= length, "release member exceeds expected size");
        hash.update(&buf[..n]);
        out.write_all(&buf[..n])?;
    }
    ensure!(total == length, "truncated release member");
    Ok(format!("{:x}", hash.finalize()))
}

pub(crate) fn extract(
    path: &Path,
    root: &Path,
    legacy: bool,
    target: Target,
    inventory: &mut Inventory,
) -> Result<()> {
    let mut tar = Archive::new(MultiGzDecoder::new(BufReader::new(File::open(path)?)));
    let mut total = 0;
    let mut seen = BTreeSet::new();
    let mut long_name: Option<Vec<u8>> = None;
    // RAW iteration keeps extension payloads bounded before tar can allocate
    // them. GNU tar uses LongName for some of the Linux wheel filenames.
    for (index, entry) in tar.entries()?.raw(true).enumerate() {
        ensure!(index < MAX_ENTRIES, "too many release archive members");
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        let size = entry.size();
        if kind.is_gnu_longname() {
            ensure!(
                long_name.is_none() && (2..=512).contains(&size),
                "invalid GNU long name"
            );
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            ensure!(
                bytes.len() as u64 == size && bytes.pop() == Some(0) && !bytes.contains(&0),
                "invalid GNU long name"
            );
            long_name = Some(bytes);
            continue;
        }
        ensure!(
            kind.is_dir() || kind.is_file(),
            "unsupported release archive member type"
        );
        ensure!(
            entry.link_name_bytes().is_none(),
            "unexpected archive link target"
        );
        let header_name = entry.path_bytes();
        let bytes = match long_name.take() {
            Some(bytes) => {
                ensure!(
                    !header_name.is_empty() && bytes.starts_with(&header_name),
                    "conflicting GNU long name"
                );
                bytes
            }
            None => header_name.into_owned(),
        };
        let raw = std::str::from_utf8(&bytes).context("invalid release pathname")?;
        let raw = if kind.is_dir() {
            raw.strip_suffix('/').unwrap_or(raw)
        } else {
            raw
        };
        let name = raw.strip_prefix("./").unwrap_or(raw);
        ensure!(
            seen.insert(name.to_ascii_lowercase()),
            "duplicate release archive path"
        );
        if kind.is_dir() {
            ensure!(
                size == 0 && directory(name, legacy),
                "unexpected release directory {name:?}"
            );
            if name != "." {
                create_dirs(&root.join(name))?;
                inventory.dirs.insert(name.to_owned());
            }
            continue;
        }
        ensure!(
            allowed(name, legacy, target),
            "unexpected release file {name:?}"
        );
        ensure!(
            (1..=MAX_FILE).contains(&size) && size <= MAX_TOTAL - total,
            "invalid expanded release size"
        );
        total += size;
        let out = root.join(name);
        for (slash, _) in name.match_indices('/') {
            inventory.dirs.insert(name[..slash].to_owned());
        }
        create_dirs(out.parent().context("missing release parent")?)?;
        let mut file = install::write_new(&out)?;
        let hash = copy_hash(&mut entry, &mut file, size)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(if executable(name) {
                0o755
            } else {
                0o644
            }))?;
        }
        file.sync_all()?;
        ensure!(
            inventory
                .files
                .insert(name.to_owned(), Member { size, hash })
                .is_none(),
            "duplicate release member"
        );
    }
    ensure!(long_name.is_none(), "dangling GNU long name");
    // Finish gzip CRC/size verification and reject a hidden second tar or an
    // unbounded zero trailer. tar-rs has already consumed the first end block.
    let mut tail = Vec::new();
    tar.into_inner().take(65537).read_to_end(&mut tail)?;
    ensure!(
        tail.len() >= 512
            && tail.len() <= 65536
            && tail.len() % 512 == 0
            && tail.iter().all(|b| *b == 0),
        "invalid end of release archive"
    );
    let prefix = if legacy { "legacy/" } else { "" };
    let specific = if legacy { LEGACY } else { CORE };
    for required in DOCS.iter().chain(specific) {
        ensure!(
            inventory.files.contains_key(&format!("{prefix}{required}")),
            "missing release file {prefix}{required}"
        );
    }
    ensure!(
        inventory.files.contains_key(target.binary(legacy)),
        "missing packaged executable"
    );
    Ok(())
}

impl Inventory {
    /// A managed cache is immutable: verify every file and directory against the
    /// freshly verified archives. The original install root can also hold instance
    /// data; only compare its exact packaged paths and never enumerate that data.
    pub(crate) fn verify(&self, root: &Path, strict: bool) -> Result<()> {
        install::check_node(root, true)?;
        for dir in &self.dirs {
            install::check_node(&root.join(dir), true)?;
        }
        if strict {
            for dir in std::iter::once("").chain(self.dirs.iter().map(String::as_str)) {
                for entry in fs::read_dir(root.join(dir))? {
                    let name = entry?
                        .file_name()
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("non-UTF-8 path in cached release"))?;
                    let relative = if dir.is_empty() {
                        name
                    } else {
                        format!("{dir}/{name}")
                    };
                    if !self.files.contains_key(&relative) && !self.dirs.contains(&relative) {
                        bail!("unexpected member in cached release: {relative:?}");
                    }
                }
            }
        }
        for (name, member) in &self.files {
            let path = root.join(name);
            install::check_node(&path, false)?;
            let file = File::open(&path)?;
            let meta = file.metadata()?;
            ensure!(
                meta.len() == member.size,
                "cached release size mismatch for {name}"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                ensure!(
                    if executable(name) {
                        meta.mode() & 0o100 != 0
                    } else {
                        meta.mode() & 0o111 == 0
                    },
                    "wrong executable mode for {name}"
                );
            }
            ensure!(
                copy_hash(file, io::sink(), member.size)? == member.hash,
                "cached release SHA-256 mismatch for {name}"
            );
        }
        Ok(())
    }

    pub(crate) fn sync_dirs(&self, _root: &Path) -> Result<()> {
        #[cfg(unix)]
        {
            for dir in self.dirs.iter().rev() {
                File::open(_root.join(dir))?.sync_all()?;
            }
            File::open(_root)?.sync_all()?;
        }
        Ok(())
    }
}
