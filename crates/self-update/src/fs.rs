use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

use anyhow::{ensure, Context, Result};

use crate::release::{hex, Target};

#[cfg(windows)]
#[path = "windows.rs"]
mod windows;

pub(crate) fn plain(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    meta.is_dir() || meta.is_file()
}

pub(crate) fn metadata(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(plain(&meta), "linked or special file at {}", path.display());
            Ok(Some(meta))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("inspect {}", path.display())),
    }
}

#[cfg(unix)]
fn trusted(path: &Path, meta: &Metadata, ancestor: bool) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no arguments and no failure case.
    let euid = unsafe { libc::geteuid() };
    let mode = meta.mode();
    ensure!(
        meta.uid() == 0 || meta.uid() == euid,
        "untrusted owner of {}",
        path.display()
    );
    let sticky_ancestor = ancestor && meta.is_dir() && mode & 0o1000 != 0;
    ensure!(
        mode & 0o022 == 0 || sticky_ancestor,
        "group- or world-writable update path: {}",
        path.display()
    );
    if meta.is_file() {
        ensure!(
            mode & 0o6000 == 0 && meta.nlink() == 1,
            "set-ID or hard-linked release file"
        );
    }
    Ok(())
}

#[cfg(windows)]
fn trusted(path: &Path, meta: &Metadata, ancestor: bool) -> Result<()> {
    windows::trusted(path, meta.is_dir(), ancestor)
}

#[cfg(not(any(unix, windows)))]
fn trusted(_: &Path, _: &Metadata, _: bool) -> Result<()> {
    anyhow::bail!("unsupported installation filesystem")
}

pub(crate) fn local_absolute(path: &Path) -> bool {
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        let mut parts = path.components();
        return matches!(parts.next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
            && parts.all(|p| !p.as_os_str().as_encoded_bytes().contains(&b':'));
    }
    #[cfg(not(windows))]
    true
}

/// Check each component before inspecting its children. A writable ancestor could
/// otherwise replace even a root-owned, correctly checksummed version directory.
pub fn check_trusted_path(path: &Path) -> Result<()> {
    ensure!(
        local_absolute(path),
        "installation requires an absolute local path without traversal or alternate streams"
    );
    for component in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let meta =
            metadata(component)?.with_context(|| format!("missing {}", component.display()))?;
        let ancestor = component != path;
        ensure!(!ancestor || meta.is_dir(), "expected a release directory");
        trusted(component, &meta, ancestor)?;
        if !ancestor && meta.is_file() {
            // A writable executable directory also permits shared-library
            // substitution even if its executable cannot itself be replaced.
            check_node(path.parent().context("missing file parent")?, true)?;
        }
    }
    Ok(())
}

pub(crate) fn check_node(path: &Path, directory: bool) -> Result<()> {
    let meta = metadata(path)?.context("missing release member")?;
    ensure!(
        meta.is_dir() == directory,
        "wrong type for {}",
        path.display()
    );
    trusted(path, &meta, false)
}

pub(crate) fn read_small(path: &Path, limit: u64) -> Result<Vec<u8>> {
    check_node(path, false)?;
    let mut bytes = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= limit, "oversized release metadata");
    Ok(bytes)
}

pub(crate) fn private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(windows)]
    {
        windows::private_dir(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(io::Error::other("unsupported filesystem"))
    }
}

pub(crate) fn store(base: &Path, kind: &str) -> Result<PathBuf> {
    let mut path = base.to_owned();
    for name in [".rustmaid-updates", kind] {
        path.push(name);
        match private_dir(&path) {
            Ok(()) => {
                #[cfg(unix)]
                File::open(path.parent().context("missing release parent")?)?.sync_all()?;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).context("create update directory; check install-root permissions or update the container image"),
        }
        check_node(&path, true)?;
    }
    Ok(path)
}

pub(crate) fn staging(versions: &Path) -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".preparing-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let tmp = builder.tempdir_in(versions)?;
    check_node(tmp.path(), true)?;
    // Windows creates this initially empty name under a trusted parent. Put all
    // contents inside an explicitly owner-only directory before downloading.
    private_dir(&tmp.path().join("private"))?;
    Ok(tmp)
}

/// Compare only local path spellings; do not look up a caller-supplied UNC path
/// or follow an alias just to reject a different installation.
pub(crate) fn same_path(input: &Path, known: &Path) -> bool {
    if input == known {
        return true;
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        let drive = |part: Option<Component<'_>>| match part {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                    Some(drive.to_ascii_uppercase())
                }
                _ => None,
            },
            _ => None,
        };
        let mut a = input.components();
        let mut b = known.components();
        let left = drive(a.next());
        return left.is_some() && left == drive(b.next()) && a.eq(b);
    }
    #[cfg(not(windows))]
    false
}

pub(crate) fn roots_from_exe(exe: &Path, target: Target) -> Result<(PathBuf, PathBuf)> {
    check_trusted_path(exe)?;
    let exe = exe.canonicalize()?;
    let current = exe
        .parent()
        .and_then(Path::parent)
        .context("expected a packaged RustMaid executable")?;
    ensure!(
        current.join(target.binary(false)) == exe,
        "self-update requires the packaged bin/rustmaid executable"
    );
    let base = if current
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|n| n == "versions")
        && current
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .is_some_and(|n| n == ".rustmaid-updates")
    {
        ensure!(
            current
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| hex(n, 40)),
            "invalid managed version directory"
        );
        current
            .ancestors()
            .nth(3)
            .context("missing managed install root")?
    } else {
        current
    };
    check_trusted_path(base)?;
    check_trusted_path(current)?;
    if base != current {
        check_trusted_path(&base.join(target.binary(false)))
            .context("managed release lacks a trusted base executable")?;
    }
    Ok((base.to_owned(), current.to_owned()))
}

pub(crate) fn check_worker_override(
    current: &Path,
    with_legacy: bool,
    target: Target,
    explicit: Option<&Path>,
) -> Result<()> {
    let paired = current.join(target.binary(true));
    let installed = metadata(&paired)?.is_some();
    if installed {
        ensure!(
            with_legacy,
            "this installation includes the managed legacy worker; update both archives together"
        );
        check_trusted_path(&paired)?;
    }
    if let Some(path) = explicit {
        ensure!(
            with_legacy && installed && same_path(path, &paired),
                "external legacy worker cannot be paired with this release; use the managed worker before updating");
    }
    Ok(())
}

pub(crate) fn write_new(path: &Path) -> Result<File> {
    Ok(OpenOptions::new().create_new(true).write(true).open(path)?)
}
