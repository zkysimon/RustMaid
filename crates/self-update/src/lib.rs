//! Verify an official release and prepare an immutable version directory.
//! This crate never changes the active pointer, starts a service or writes to
//! a live instance. The only processes it starts are local release preflights.

mod archive;
mod fs;
mod overlay;
mod probe;
mod release;

use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{ensure, Context, Result};
use archive::Inventory;
pub use fs::{check_trusted_path, install_from_state, prepare_state_root, update_state_root};
pub use overlay::legacy_site_packages;
use probe::Info;
use release::{Github, Target};

#[derive(Debug, PartialEq, Eq)]
pub enum Prepared {
    Current {
        tag: String,
    },
    Ready {
        tag: String,
        commit: String,
        directory: PathBuf,
    },
}

/// Both roots must identify the installation of the actual running executable.
/// Set `with_legacy` for a paired worker. An external CLI worker override must
/// be checked by the caller, which owns CLI resolution and process relaunch.
/// `force` re-prepares even the running commit, without overwriting any version.
/// Paired releases prepare the verified wheels under
/// `base/.rustmaid-updates/python/<commit>/site-packages` using the matching
/// local CPython with pip or its standard offline venv/ensurepip bundle.
/// The staged worker must start successfully before returning `Prepared::Ready`.
/// On error keep serving the current deployment.
pub async fn prepare(
    base: &Path,
    current: &Path,
    with_legacy: bool,
    force: bool,
) -> Result<Prepared> {
    let target = Target::host()?;
    let (real_base, real_current) = fs::roots_from_exe(&std::env::current_exe()?, target)?;
    ensure!(
        fs::same_path(base, &real_base) && fs::same_path(current, &real_current),
        "update roots do not match the running release executable"
    );
    let explicit = std::env::var_os("PAGERMAID_LEGACY_HOST");
    fs::check_worker_override(
        &real_current,
        with_legacy,
        target,
        explicit.as_deref().map(Path::new),
    )?;
    prepare_from(
        &Github::official()?,
        &real_base,
        &real_current,
        target,
        with_legacy,
        force,
    )
    .await
}

fn running_info(
    current: &Path,
    managed: bool,
    target: Target,
    with_legacy: bool,
) -> Result<Option<Info>> {
    if fs::metadata(&current.join("RELEASE-INFO.json"))?.is_none() {
        ensure!(!managed, "managed version lacks its release metadata");
        return Ok(None);
    }
    let core = Info::read(current, target, false)?;
    if managed {
        ensure!(
            current.file_name().and_then(|n| n.to_str()) == Some(core.commit.as_str()),
            "managed directory and running commit differ"
        );
    }
    if with_legacy {
        if fs::metadata(&current.join("legacy"))?.is_none() {
            return Ok(None);
        }
        fs::check_node(&current.join("legacy"), true)?;
        let has_info = fs::metadata(&current.join("legacy/RELEASE-INFO.json"))?.is_some();
        ensure!(
            has_info || !managed,
            "managed worker lacks its release metadata"
        );
        if !has_info {
            return Ok(None);
        }
        let worker = Info::read(current, target, true)?;
        ensure!(
            worker.commit == core.commit && worker.version == core.version,
            "running core and legacy release metadata differ"
        );
    }
    Ok(Some(core))
}

async fn prepare_from(
    github: &Github,
    base: &Path,
    current: &Path,
    target: Target,
    with_legacy: bool,
    force: bool,
) -> Result<Prepared> {
    let versions = update_state_root(base)?.join(".rustmaid-updates/versions");
    let running = running_info(
        current,
        current.parent() == Some(versions.as_path()),
        target,
        with_legacy,
    )?;
    let release = github.latest().await?;
    let commit = github.commit(&release).await?;
    if !force && running.as_ref().is_some_and(|info| info.commit == commit) {
        // Identity only. No cache is selected, activated, executed or reused.
        return Ok(Prepared::Current { tag: release.tag });
    }
    // Even if a paired environment needs repair, retain the verified core
    // identity as our downgrade guard. For a source/unpackaged executable
    // without release metadata (or an empty commit) keep the historical path.
    let running_core = if let Some(info) = running {
        Some(info)
    } else if with_legacy {
        running_info(current, current.parent() == Some(versions.as_path()), target, false)?
    } else {
        None
    };
    if let Some(info) = running_core.filter(|info| !info.commit.is_empty()) {
        github.ensure_forward(&info.commit, &commit).await?;
    }
    let manifest = github.manifest(&release).await?;
    let directory = fs::store(base, "versions")?.join(&commit);
    let cached = fs::metadata(&directory)?.is_some();
    let layer_destination = if with_legacy {
        Some(fs::store(base, "python")?.join(&commit))
    } else {
        None
    };
    let staging = Arc::new(fs::staging(&versions)?);
    let private = staging.path().join("private");
    let layout = private.join(".rustmaid-updates");
    fs::private_dir(&layout)?;
    fs::private_dir(&layout.join("versions"))?;
    let payload = layout.join("versions").join(&commit);
    let scratch = private.join("probe");
    fs::private_dir(&payload)?;
    fs::private_dir(&scratch)?;

    github
        .archive(
            &release,
            &manifest,
            &target.core_name(),
            &private.join("core.tar.gz"),
        )
        .await?;
    if with_legacy {
        github
            .archive(
                &release,
                &manifest,
                &target.legacy_name(),
                &private.join("legacy.tar.gz"),
            )
            .await?;
    }
    let expected = commit.clone();
    let dest = directory.clone();
    let staged = payload.clone();
    // Keep staging alive through cancellation of a blocking tar/verification operation.
    let owner = Arc::clone(&staging);
    let (inventory, core, wheel_metadata) = tokio::task::spawn_blocking(move || -> Result<_> {
        let _owner = owner;
        let mut inventory = Inventory::default();
        archive::extract(
            &private.join("core.tar.gz"),
            &staged,
            false,
            target,
            &mut inventory,
        )?;
        let core = Info::read(&staged, target, false)?;
        ensure!(
            core.commit == expected,
            "core archive does not match the GitHub tag commit"
        );
        let wheel_metadata = if with_legacy {
            archive::extract(
                &private.join("legacy.tar.gz"),
                &staged,
                true,
                target,
                &mut inventory,
            )?;
            let worker = Info::read(&staged, target, true)?;
            ensure!(
                worker.commit == expected && worker.version == core.version,
                "legacy archive does not match the selected core release"
            );
            Some(probe::legacy(&staged, &inventory, target)?)
        } else {
            None
        };
        if cached {
            inventory
                .verify(&dest, true)
                .context("existing version directory failed verification")?;
        }
        inventory.sync_dirs(&staged)?;
        Ok((inventory, core, wheel_metadata))
    })
    .await
    .context("release verification task failed")??;
    let layer = layout.join("python").join(&commit);
    let receipt = if let (Some(wheel_metadata), Some(dest)) = (&wheel_metadata, &layer_destination)
    {
        let exists = fs::metadata(dest)?.is_some();
        ensure!(
            !cached || exists,
            "existing managed legacy version is missing its dependency layer"
        );
        fs::private_dir(&layout.join("python"))?;
        fs::private_dir(&layer)?;
        probe::install(&payload, &layer, &scratch, target, wheel_metadata).await?;
        let source = layer.clone();
        let release_dir = payload.clone();
        let owner = Arc::clone(&staging);
        let version = core.version.clone();
        let receipt = tokio::task::spawn_blocking(move || {
            let _owner = owner;
            overlay::Receipt::seal(&source, &release_dir, target, &core)
        })
        .await??;
        probe::preflight(&payload, &scratch, target, &version, true).await?;
        Some(receipt)
    } else {
        probe::preflight(&payload, &scratch, target, &core.version, false).await?;
        None
    };

    // Publish the complete layer first. No newly published release can ever
    // reference a partially installed layer. A later retry verifies an orphaned
    // immutable layer if the final directory move failed.
    if let (Some(receipt), Some(dest)) = (receipt, layer_destination) {
        let owner = Arc::clone(&staging);
        tokio::task::spawn_blocking(move || {
            let _owner = owner;
            receipt.verify_cache(&layer)?;
            overlay::publish_layer(&layer, &dest, &receipt)
        })
        .await??;
    }
    if !cached {
        if let Err(error) = publish(&payload, &directory) {
            if fs::metadata(&directory)?.is_none() {
                return Err(error).context("atomically publish verified release");
            }
            let dest = directory.clone();
            tokio::task::spawn_blocking(move || inventory.verify(&dest, true)).await??;
        }
        #[cfg(unix)]
        std::fs::File::open(&versions)?.sync_all()?;
    }
    Ok(Prepared::Ready {
        tag: release.tag,
        commit,
        directory,
    })
}

#[cfg(target_os = "linux")]
fn publish(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    Ok(renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?)
}

#[cfg(windows)]
fn publish(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};
    let from: Vec<_> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<_> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    // Same-volume move, without either REPLACE_EXISTING or COPY_ALLOWED.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux")))]
fn publish(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "unsupported release target",
    ))
}

#[cfg(test)]
mod tests;
