use std::{
    fs::{self, File, Metadata, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use anyhow::{bail, ensure, Context, Result};
use unicode_normalization::UnicodeNormalization;

pub(crate) const WORK: &str = ".pagermaid-backup-v1";
pub(crate) const SIBLING_PREFIX: &str = ".pagermaid-backup-v1-";
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Scope {
    #[default]
    Instance,
    // Same journal and recovery rules as Instance, with private Windows ACLs
    // for the new instance's credentials as well as the staging directory.
    Import,
    Assets,
}

impl Scope {
    pub(crate) fn create_dir(self, path: &Path) -> io::Result<()> {
        match self {
            Self::Instance => private_dir(path),
            Self::Import | Self::Assets => crate::legacy::private_dir(path),
        }
    }

    pub(crate) fn create_file(self, path: &Path) -> io::Result<File> {
        match self {
            Self::Instance => private_file(path),
            Self::Import | Self::Assets => crate::legacy::private_file(path),
        }
    }

    pub(crate) fn workspace(self) -> &'static str {
        match self {
            Self::Instance | Self::Import => WORK,
            Self::Assets => ".pagermaid-assets-v1",
        }
    }

    pub(crate) fn validate(self, name: &str, directory: bool) -> Result<()> {
        if self != Self::Assets {
            let root = name.split('/').next().unwrap_or("");
            ensure!(
                (matches!(root, "data" | "plugins") && (root != name || directory))
                    || (name == "config.yml" && !directory),
                "unexpected backup member: {name:?}"
            );
        } else {
            ensure!(
                (live_file(name) && !directory)
                    || !name
                        .split('/')
                        .any(|part| identity(part).starts_with(".PAGERMAID-")),
                "reserved control path: {name:?}"
            );
        }
        portable(name, directory)
    }
}

pub(crate) const MAX_PATH: usize = 4096;

const LIVE_FILES: &[&str] = &[
    "DATA/.PAGERMAID-SESSION.LOCK",
    "DATA/PAGERMAID-RUST.LOCK",
    "DATA/WATCHDOG-RESTARTS.JSONL",
];

/// Archive, staging and mounted plugin directories can have different
/// rules for case and canonical Unicode equivalence.
pub(crate) fn identity(name: &str) -> String {
    name.nfd().flat_map(char::to_uppercase).nfd().collect()
}

pub(crate) fn live_file(relative: &str) -> bool {
    LIVE_FILES.contains(&identity(relative).as_str())
}

/// Require a single spelling for a portable relative path, before handing it
/// to the host's path parser. In particular a Windows drive or ADS must never
/// acquire a different meaning when an archive moves between platforms.
fn portable(name: &str, directory: bool) -> Result<()> {
    ensure!(name.len() <= MAX_PATH, "backup member path is too long");
    let upper = identity(name);
    for live in LIVE_FILES {
        ensure!(
            !upper
                .strip_prefix(live)
                .is_some_and(|suffix| suffix.starts_with('/') || (suffix.is_empty() && directory)),
            "process file used as a directory: {name:?}"
        );
    }
    for part in name.split('/') {
        let folded = identity(part);
        let stem = folded.split('.').next().unwrap_or("").trim_end_matches(' ');
        let device = matches!(stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
            || ["COM", "LPT"].iter().any(|prefix| {
                stem.strip_prefix(prefix).is_some_and(|n| {
                    matches!(
                        n,
                        "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                })
            });
        ensure!(
            !part.is_empty()
                && !part.ends_with(['.', ' '])
                && !part
                    .chars()
                    .any(|c| c.is_control() || r#"<>:"\|?*"#.contains(c))
                && !part
                    .as_bytes()
                    .windows(2)
                    .any(|p| p[0] == b'~' && p[1].is_ascii_digit())
                && !device
                && !folded.starts_with(".PAGERMAID-BACKUP-V1-"),
            "unsafe backup member name: {name:?}"
        );
    }
    Ok(())
}

pub(crate) fn local_path(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        if let Some(Component::Prefix(prefix)) = path.components().next() {
            ensure!(
                matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)),
                "expected a local disk path"
            );
        }
    }
    #[cfg(not(windows))]
    let _ = path;
    Ok(())
}

pub(crate) fn root(path: &Path) -> Result<PathBuf> {
    local_path(path)?;
    let meta = metadata(path)?.context("instance directory does not exist")?;
    ensure!(meta.is_dir(), "expected an ordinary instance directory");
    let path = path.canonicalize()?;
    local_path(&path)?;
    Ok(path)
}

pub(crate) fn archive_path(root: &Path, path: &Path) -> Result<PathBuf> {
    local_path(path)?;
    let parent = path.parent().context("missing archive directory")?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let path = parent
        .canonicalize()?
        .join(path.file_name().context("missing archive name")?);
    local_path(&path)?;
    if let Some(meta) = metadata(&path)? {
        ensure!(meta.is_file(), "expected an ordinary archive file");
    }
    // Resolve the final component as well on case-insensitive filesystems.
    // A short filename must not be allowed to address the instance lock.
    let checked = if path.exists() {
        path.canonicalize()?
    } else {
        path.clone()
    };
    if let Ok(relative) = checked.strip_prefix(root) {
        let first = relative
            .components()
            .next()
            .context("missing archive name")?;
        let name = identity(&first.as_os_str().to_string_lossy());
        ensure!(
            !matches!(name.as_str(), "DATA" | "PLUGINS" | "CONFIG.YML")
                && !name.starts_with(".PAGERMAID-"),
            "select an archive outside the instance's data, plugins, configuration and control paths"
        );
    }
    Ok(path)
}

/// lstat including dangling symlinks and Windows junctions.
pub(crate) fn metadata(path: &Path) -> Result<Option<Metadata>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("inspect {}", path.display())),
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "unexpected reparse point at {}",
            path.display()
        );
    }
    ensure!(
        meta.is_file() || meta.is_dir(),
        "unexpected link or special file at {}",
        path.display()
    );
    Ok(Some(meta))
}

/// Check parents first, including for absent leaves. Calling lstat directly on
/// root/data/x would already follow a link at data.
pub(crate) fn inspect(root: &Path, relative: &str) -> Result<Option<Metadata>> {
    let mut current = root.to_owned();
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        current.push(part);
        let Some(meta) = metadata(&current)? else {
            return Ok(None);
        };
        if parts.peek().is_none() {
            return Ok(Some(meta));
        }
        ensure!(meta.is_dir(), "expected directory at {}", current.display());
    }
    bail!("empty relative path")
}

// Different hard-link names for the same database have different WAL paths.
// Do not open a selected SQLite file or companion under an ambiguous name.
pub(crate) fn require_single_link(path: &Path) -> Result<()> {
    #[cfg(unix)]
    let links = {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path)?.nlink()
    };
    #[cfg(windows)]
    let links = {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        let file = File::open(path)?;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        info.nNumberOfLinks
    };
    #[cfg(any(unix, windows))]
    ensure!(
        links == 1,
        "file has multiple filesystem names: {}",
        path.display()
    );
    Ok(())
}

pub(crate) fn private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    fs::create_dir(path)
}

pub(crate) fn private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

pub(crate) fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Move only between entries in the same directory. All publication, commit
/// and rollback renames use this operation, even when plugins is another mount.
pub(crate) fn rename(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let wide = |p: &Path| -> Vec<u16> { p.as_os_str().encode_wide().chain(Some(0)).collect() };
        // Both buffers are NUL-terminated and live for the duration of the call.
        if unsafe {
            MoveFileExW(
                wide(from).as_ptr(),
                wide(to).as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(not(windows))]
    fs::rename(from, to)?;
    sync_dir(to.parent().expect("rename destination has parent"))
}
