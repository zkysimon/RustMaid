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

// Only official GHCR images install this root-owned marker. The OS-reported
// executable and a fixed, private instance mount determine the store; do not
// accept a path from the environment, command line, selection file or marker.
#[cfg(target_os = "linux")]
const IMAGE: &str = "/opt/rustmaid";
#[cfg(target_os = "linux")]
const IMAGE_STATES: &str = "/rustmaid/workdir/.rustmaid-releases";

#[cfg(target_os = "linux")]
fn image_scope(bytes: &[u8], target: Target) -> Result<&str> {
    let value = std::str::from_utf8(bytes)?
        .strip_suffix('\n')
        .context("invalid image scope")?;
    let (commit, build) = value.split_once('-').context("invalid image scope")?;
    let (variant, platform) = build.split_once('-').context("invalid image scope")?;
    ensure!(
        hex(commit, 40) && matches!(variant, "core" | "legacy") && platform == target.0,
        "invalid image scope"
    );
    Ok(value)
}

#[cfg(target_os = "linux")]
fn scoped_store(stores: &Path, marker: &[u8], target: Target) -> Result<PathBuf> {
    Ok(stores.join(image_scope(marker, target)?))
}

/// Parent of this installation's .rustmaid-updates. Official images leave the
/// embedded binaries read-only. Bound the selection by the exact bundled image
/// revision/flavor so recreating with a different (even older) image honors it.
pub fn update_state_root(base: &Path) -> Result<PathBuf> {
    #[cfg(target_os = "linux")]
    if base == Path::new(IMAGE) {
        let marker = base.join(".image-release-updates");
        if metadata(&marker)?.is_some() {
            use std::os::unix::fs::MetadataExt;
            check_trusted_path(&marker)?;
            ensure!(
                fs::symlink_metadata(&marker)?.uid() == 0,
                "image update marker must be owned by root"
            );
            let bytes = read_small(&marker, 128)?;
            return scoped_store(Path::new(IMAGE_STATES), &bytes, Target::host()?);
        }
    }
    Ok(base.to_owned())
}

/// Return the read-only base image only for its own complete, fixed store
/// path. Managed versions belonging to a different image cannot adopt it.
pub fn install_from_state(state: &Path) -> Result<PathBuf> {
    #[cfg(target_os = "linux")]
    if state.parent() == Some(Path::new(IMAGE_STATES)) {
        let image = Path::new(IMAGE);
        ensure!(
            update_state_root(image)? == state,
            "release belongs to a different base image"
        );
        return Ok(image.to_owned());
    }
    Ok(state.to_owned())
}

pub fn prepare_state_root(base: &Path) -> Result<PathBuf> {
    let state = update_state_root(base)?;
    if state != base {
        let scopes = state.parent().context("missing image scopes")?;
        check_trusted_path(scopes.parent().context("missing image workdir")?)?;
        for dir in [scopes, state.as_path()] {
            match private_dir(dir) {
                Ok(()) => File::open(dir.parent().context("missing state parent")?)?.sync_all()?,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e).context("create private image update directory"),
            }
            check_trusted_path(dir)?;
            check_node(dir, true)?;
        }
    }
    Ok(state)
}

pub(crate) fn store(base: &Path, kind: &str) -> Result<PathBuf> {
    let mut path = prepare_state_root(base)?;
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
    let base = install_from_state(base)?;
    check_trusted_path(&base)?;
    check_trusted_path(current)?;
    if base != current {
        check_trusted_path(&base.join(target.binary(false)))
            .context("managed release lacks a trusted base executable")?;
    }
    Ok((base, current.to_owned()))
}

pub(crate) fn check_worker_override(
    current: &Path,
    with_legacy: bool,
    target: Target,
    explicit: Option<&Path>,
) -> Result<()> {
    let paired = current.join(target.binary(true));
    let installed = metadata(&paired)?.is_some();
    ensure!(
        installed && with_legacy,
        "self-update requires the complete RustMaid package with its paired Python worker"
    );
    check_node(&paired, false)?;
    check_trusted_path(&paired)?;
    if let Some(path) = explicit {
        ensure!(
            same_path(path, &paired),
            "external Python worker cannot be paired with this release; use the managed worker before updating"
        );
    }
    Ok(())
}

pub(crate) fn write_new(path: &Path) -> Result<File> {
    Ok(OpenOptions::new().create_new(true).write(true).open(path)?)
}

#[cfg(all(target_os = "linux", test))]
mod image_tests {
    use super::*;

    #[test]
    fn image_namespaces_bind_commit_flavor_and_target_not_paths() {
        let sha = "0".repeat(40);
        let target = Target("x86_64-unknown-linux-gnu");
        for flavor in ["core", "legacy"] {
            let name = format!("{sha}-{flavor}-{}", target.0);
            assert_eq!(
                image_scope(format!("{name}\n").as_bytes(), target).unwrap(),
                name
            );
        }
        for bad in [
            format!("{sha}-core-aarch64-unknown-linux-gnu\n"),
            format!("{sha}-anything-{}\n", target.0),
            format!("{sha}-../core-{}\n", target.0),
            format!("{sha}-core-{}\nextra", target.0),
            "HEAD-core\n".into(),
        ] {
            assert!(image_scope(bad.as_bytes(), target).is_err());
        }
    }

    #[test]
    fn upgrading_from_either_alpha3_image_does_not_reuse_or_delete_its_overlay() -> Result<()> {
        let target = Target("x86_64-unknown-linux-gnu");
        let old = "970bd003c804c982c0b34be2567bb070aa09b8a6";
        let new = "2000000000000000000000000000000000000000";
        let work = tempfile::tempdir()?;
        let stores = work.path().join(".rustmaid-releases");
        fs::create_dir(&stores)?;
        let session = work.path().join("account.session");
        fs::write(&session, b"keep")?;
        let marker = |commit: &str, variant: &str| format!("{commit}-{variant}-{}\n", target.0);
        let fresh = scoped_store(&stores, marker(new, "legacy").as_bytes(), target)?;
        for variant in ["core", "legacy"] {
            let key = marker(old, variant);
            let previous = scoped_store(&stores, key.as_bytes(), target)?;
            let pointer = previous.join(".rustmaid-updates/selection.json");
            fs::create_dir_all(pointer.parent().unwrap())?;
            fs::write(&pointer, b"alpha.3 pointer")?;
            assert_ne!(previous, fresh);
            assert!(!fresh.join(".rustmaid-updates/selection.json").exists());
            // Recreating the previous image selects its previous immutable state.
            assert_eq!(
                fs::read(
                    scoped_store(&stores, key.as_bytes(), target)?
                        .join(".rustmaid-updates/selection.json")
                )?,
                b"alpha.3 pointer"
            );
        }
        assert_eq!(fs::read(session)?, b"keep");
        Ok(())
    }

    #[test]
    fn the_verifiers_private_staging_base_is_not_a_published_image_slot() -> Result<()> {
        let inside =
            Path::new(IMAGE_STATES).join("image/.rustmaid-updates/versions/.preparing-x/private");
        assert_eq!(install_from_state(&inside)?, inside);
        assert!(install_from_state(&Path::new(IMAGE_STATES).join("other-image")).is_err());
        Ok(())
    }
}
