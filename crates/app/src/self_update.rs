//! The executable in the original package stays in place, including on Windows.
//! It supervises one account process at a time. Only this installation's release
//! metadata and atomic slot selection participate in executable discovery.
use std::{
    env,
    ffi::{OsStr, OsString},
    fmt,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
    time::Duration,
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use clap::Parser;
use fs2::FileExt;
use rustmaid_self_update::{install_from_state, prepare_state_root, update_state_root, Prepared};
use serde::{Deserialize, Serialize};

use crate::cli::{Cli, Command as Operation};

const STORE: &str = ".rustmaid-updates";
const INDEX: &str = "selection.json";
const CHILD: &str = "--rustmaid-release-child-v1";
const IMAGE_PROBE: &str = "--rustmaid-image-update-probe-v1";
pub(crate) const RELAUNCH: i32 = 75;
const REPO: &str = "zkysimon/RustMaid";
static LIVE: OnceLock<Installation> = OnceLock::new();
static TRIAL: AtomicBool = AtomicBool::new(false);

pub(crate) fn awaiting_confirmation() -> bool {
    TRIAL.load(Ordering::Acquire)
}

#[derive(Debug)]
struct Deployment(&'static str);

impl fmt::Display for Deployment {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.0)
    }
}

impl std::error::Error for Deployment {}

const UNPACKAGED: &str = "Self-update requires the unpacked official RustMaid release. Update a source build with its build procedure.";
const PERMISSION: &str = "RustMaid needs write access to its release installation. Check the service account and read-only mounts.";
const UNTRUSTED: &str =
    "The RustMaid installation or update directory has unsafe ownership, permissions or links.";
const EXTERNAL: &str = "Install the complete RustMaid release with its paired Python worker; remove any external legacy-host override before updating.";
const LEGACY_ENV: &str = "The selected release's Python plugin dependencies could not be verified.";
#[cfg(target_os = "linux")]
const CONTAINER: &str = "This image does not opt in to release updates. Use the official RustMaid image with the existing instance volume, or update your custom image on its host.";
const BUSY: &str = "Another RustMaid update is in progress.";
const OFFLINE: &str =
    "RustMaid updates require the running account service or the local update command.";

pub(crate) fn public_error(error: &anyhow::Error) -> &'static str {
    error.downcast_ref::<Deployment>().map_or(
        "RustMaid could not apply the release update. Check the service log.",
        |error| error.0,
    )
}

pub(crate) fn display_tag(tag: &str) -> &str {
    if !tag.is_empty()
        && tag.len() <= 90
        && tag
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-+".contains(&c))
    {
        tag
    } else {
        "release"
    }
}

fn program(name: &str) -> String {
    format!("{name}{}", env::consts::EXE_SUFFIX)
}

fn valid_commit(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Slot {
    #[default]
    Bundled,
    Version(String),
}

impl Slot {
    fn directory(&self, base: &Path) -> Result<PathBuf> {
        match self {
            Self::Bundled => Ok(base.to_owned()),
            Self::Version(commit) => {
                ensure!(valid_commit(commit), "invalid RustMaid version slot");
                Ok(update_state_root(base)?
                    .join(STORE)
                    .join("versions")
                    .join(commit))
            }
        }
    }
}

// A trial retains the exact last good selection. Publication and confirmation
// are separate atomic writes. A failed launch clears only its own trial.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    stable: Slot,
    previous: Option<Slot>,
    pending: Option<Slot>,
}

impl Selection {
    fn selected(&self) -> &Slot {
        self.pending.as_ref().unwrap_or(&self.stable)
    }

    fn confirm(&mut self) {
        if let Some(next) = self.pending.take() {
            let rollback = self.previous.as_ref() == Some(&next);
            let old = std::mem::replace(&mut self.stable, next);
            self.previous = (!rollback).then_some(old);
        }
    }
}

#[derive(Deserialize)]
struct Release {
    schema: u32,
    repository: String,
    commit: String,
    target: String,
    version: String,
    flavor: String,
}

#[derive(Clone, Debug)]
struct Installation {
    base: PathBuf,
    running: Slot,
}

fn metadata(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(m)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("inspect {}", path.display())),
    }
}

fn trusted(path: &Path, directory: bool) -> Result<()> {
    rustmaid_self_update::check_trusted_path(path).context(Deployment(UNTRUSTED))?;
    ensure!(
        fs::symlink_metadata(path)?.is_dir() == directory,
        Deployment(UNTRUSTED)
    );
    Ok(())
}

fn require_writable(directory: &Path) -> Result<()> {
    trusted(directory, true)?;
    #[cfg(unix)]
    ensure!(
        !fs::metadata(directory)?.permissions().readonly(),
        Deployment(PERMISSION)
    );
    drop(tempfile::NamedTempFile::new_in(directory).context(Deployment(PERMISSION))?);
    Ok(())
}

fn small_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    trusted(path, false)?;
    let mut bytes = Vec::new();
    File::open(path)?
        .take(16 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 16 * 1024, "oversize installation metadata");
    serde_json::from_slice(&bytes).with_context(|| format!("read {}", path.display()))
}

fn check_tree(root: &Path) -> Result<()> {
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        trusted(&dir, true)?;
        for item in fs::read_dir(&dir)? {
            let item = item?;
            if item.file_type()?.is_dir() {
                dirs.push(item.path());
            } else {
                trusted(&item.path(), false)?;
            }
        }
    }
    Ok(())
}

fn manifest(directory: &Path, flavor: &str) -> Result<Release> {
    trusted(directory, true)?;
    let release: Release = small_json(&directory.join("RELEASE-INFO.json"))?;
    ensure!(
        release.schema == 1
            && release.repository == REPO
            && release.flavor == flavor
            && !release.version.is_empty()
            && !release.target.is_empty()
            && (release.commit.is_empty() || valid_commit(&release.commit)),
        "invalid {flavor} release metadata"
    );
    Ok(release)
}

impl Installation {
    fn locate(exe: &Path) -> Result<Option<Self>> {
        let Some(bin) = exe
            .parent()
            .filter(|p| p.file_name() == Some(OsStr::new("bin")))
        else {
            return Ok(None);
        };
        if exe.file_name() != Some(OsStr::new(&program("rustmaid"))) {
            return Ok(None);
        }
        let directory = bin.parent().context("missing RustMaid release directory")?;
        let versions = directory.parent();
        if let Some(store) = versions
            .filter(|p| p.file_name() == Some(OsStr::new("versions")))
            .and_then(Path::parent)
            .filter(|p| p.file_name() == Some(OsStr::new(STORE)))
        {
            let commit = directory
                .file_name()
                .and_then(OsStr::to_str)
                .context("invalid version directory")?;
            ensure!(valid_commit(commit), "invalid version directory");
            return Ok(Some(Self {
                base: install_from_state(store.parent().context("missing base release")?)?
                    .canonicalize()?,
                running: Slot::Version(commit.into()),
            }));
        }
        if metadata(&directory.join("RELEASE-INFO.json"))?.is_none() {
            return Ok(None);
        }
        Ok(Some(Self {
            base: directory.canonicalize()?,
            running: Slot::Bundled,
        }))
    }

    fn current() -> Result<Self> {
        let exe = env::current_exe()?;
        let install = Self::locate(&exe)?.ok_or(Deployment(UNPACKAGED))?;
        trusted(&exe, false)?;
        Ok(install)
    }

    fn check_base(&self) -> Result<Release> {
        let release = manifest(&self.base, "core")?;
        trusted(&self.base.join("bin"), true)?;
        trusted(&self.base.join("bin").join(program("rustmaid")), false)?;
        Ok(release)
    }

    fn release(&self, slot: &Slot) -> Result<(PathBuf, Release)> {
        let base = self.check_base()?;
        let directory = slot.directory(&self.base)?;
        let Slot::Version(commit) = slot else {
            return Ok((directory, base));
        };
        let store = update_state_root(&self.base)?.join(STORE);
        trusted(&store, true)?;
        trusted(&store.join("versions"), true)?;
        let release = manifest(&directory, "core")?;
        ensure!(
            &release.commit == commit && release.target == base.target,
            "version directory does not match the RustMaid release"
        );
        trusted(&directory.join("bin"), true)?;
        trusted(&directory.join("bin").join(program("rustmaid")), false)?;
        Ok((directory, release))
    }

    fn executable(&self, slot: &Slot) -> Result<PathBuf> {
        let (directory, _) = self.release(slot)?;
        let bin = directory.join("bin");
        // The base may also host instance data. Inspect its executable
        // directory only. Every file in an immutable slot belongs to the release.
        check_tree(if slot == &Slot::Bundled {
            &bin
        } else {
            &directory
        })?;
        ensure!(
            self.has_legacy(slot)? || !self.has_legacy(&Slot::Bundled)?,
            "selected release lacks the paired Python worker"
        );
        Ok(bin.join(program("rustmaid")))
    }

    fn has_legacy(&self, slot: &Slot) -> Result<bool> {
        let (directory, core) = self.release(slot)?;
        let worker = directory.join("bin").join(program("pagermaid-legacy-host"));
        let legacy = directory.join("legacy");
        if metadata(&worker)?.is_none() && metadata(&legacy)?.is_none() {
            return Ok(false);
        }
        trusted(&worker, false)?;
        let worker = manifest(&legacy, "legacy")?;
        ensure!(
            worker.commit == core.commit
                && worker.version == core.version
                && worker.target == core.target,
            "the installed Python worker does not match the RustMaid executable"
        );
        Ok(true)
    }

    fn check_worker(&self, explicit: Option<&Path>) -> Result<()> {
        let Some(worker) = explicit else {
            return Ok(());
        };
        // Accept an explicit path to the packaged worker (including an older
        // immutable slot in the original argv). Rebind it to the selected pair.
        ensure!(worker.is_absolute(), Deployment(EXTERNAL));
        let path = worker.canonicalize().context(Deployment(EXTERNAL))?;
        ensure!(
            path.file_name() == Some(OsStr::new(&program("pagermaid-legacy-host"))),
            Deployment(EXTERNAL)
        );
        let core = path.with_file_name(program("rustmaid"));
        let paired = Self::locate(&core)?
            .filter(|i| i.base == self.base)
            .ok_or(Deployment(EXTERNAL))?;
        ensure!(paired.has_legacy(&paired.running)?, Deployment(EXTERNAL));
        Ok(())
    }

    fn selection(&self) -> Result<Selection> {
        let store = update_state_root(&self.base)?.join(STORE);
        if metadata(&store)?.is_none() {
            return Ok(Selection::default());
        }
        trusted(&store, true)?;
        let path = store.join(INDEX);
        if metadata(&path)?.is_none() {
            return Ok(Selection::default());
        }
        let selection: Selection = small_json(&path)?;
        for slot in std::iter::once(&selection.stable)
            .chain(&selection.previous)
            .chain(&selection.pending)
        {
            slot.directory(&self.base)?;
        }
        Ok(selection)
    }

    fn lock(&self) -> Result<File> {
        self.install_lock(false)
    }

    fn install_lock(&self, wait: bool) -> Result<File> {
        self.check_base()?;
        let store = prepare_state_root(&self.base)?.join(STORE);
        for dir in [&store, &store.join("versions")] {
            if metadata(dir)?.is_none() {
                #[cfg(unix)]
                let created = {
                    use std::os::unix::fs::DirBuilderExt;
                    fs::DirBuilder::new().mode(0o700).create(dir)
                };
                #[cfg(windows)]
                let created = {
                    use pagermaid_backup::legacy::windows_security::{
                        create_directory, Local, DIRECTORY_DACL,
                    };
                    create_directory(dir, &Local::descriptor(DIRECTORY_DACL)?)
                };
                #[cfg(not(any(unix, windows)))]
                let created = fs::create_dir(dir);
                if let Err(error) = created {
                    if error.kind() != io::ErrorKind::AlreadyExists {
                        return Err(error).context(Deployment(PERMISSION));
                    }
                }
            }
            trusted(dir, true)?;
        }
        let path = store.join("switch.lock");
        if metadata(&path)?.is_some() {
            trusted(&path, false)?;
        }
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(&path).context(Deployment(PERMISSION))?;
        trusted(&path, false)?;
        let locked = if wait {
            FileExt::lock_exclusive(&file)
        } else {
            FileExt::try_lock_exclusive(&file)
        };
        locked.map_err(|error| {
            let why = if error.kind() == io::ErrorKind::WouldBlock
                || error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
            {
                BUSY
            } else {
                PERMISSION
            };
            anyhow::Error::new(error).context(Deployment(why))
        })?;
        Ok(file)
    }

    fn write(&self, state: &Selection) -> Result<()> {
        let store = update_state_root(&self.base)?.join(STORE);
        let mut tmp = tempfile::NamedTempFile::new_in(&store).context(Deployment(PERMISSION))?;
        serde_json::to_writer(&mut tmp, state)?;
        tmp.write_all(b"\n")?;
        tmp.as_file().sync_all()?;
        tmp.persist(store.join(INDEX))
            .context(Deployment(PERMISSION))?;
        #[cfg(unix)]
        {
            File::open(&store)?.sync_all()?;
            File::open(store.parent().context("missing state directory")?)?.sync_all()?;
        }
        Ok(())
    }

    fn confirm_running(&self) -> Result<()> {
        if self.selection()?.pending.as_ref() == Some(&self.running) {
            let _lock = self.lock()?;
            let mut state = self.selection()?;
            if state.pending.as_ref() == Some(&self.running) {
                state.confirm();
                self.write(&state)?;
            }
        }
        Ok(())
    }

    fn reject_trial(&self, expected: &Selection) -> Result<bool> {
        if expected.pending.is_none() || self.selection()? != *expected {
            return Ok(false);
        }
        let _lock = self.install_lock(true)?;
        let mut state = self.selection()?;
        if state != *expected {
            return Ok(false);
        }
        state.pending = None;
        self.write(&state)?;
        Ok(true)
    }
}

pub(crate) enum Update {
    Current(String),
    InProgress,
    Ready(Plan),
}

// The install lock covers verification, preflight, account shutdown and the
// pointer replacement. Releasing a discarded plan leaves the selection intact.
pub(crate) struct Plan {
    install: Installation,
    _lock: File,
    next: Selection,
    pub(crate) tag: String,
    /// Manifest of the verified candidate; never infer this from a human-readable tag.
    pub(crate) target_commit: String,
}

impl Plan {
    pub(crate) fn activate(self) -> Result<()> {
        let before = self.install.selection()?;
        if let Err(error) = self.install.write(&self.next) {
            if self.install.selection().is_ok_and(|now| now == self.next) {
                self.install
                    .write(&before)
                    .context("restore selection after publication failure")?;
            }
            return Err(error);
        }
        Ok(())
    }
}

// External selections originate from another trusted CLI process. Keep its
// exact state snapshot so a failed drain cannot undo a subsequent update.
pub(crate) enum Switch {
    Prepared(Plan),
    Published(Published),
}

pub(crate) struct Published {
    install: Installation,
    observed: Selection,
}

impl Switch {
    pub(crate) fn activate(self) -> Result<()> {
        match self {
            Self::Prepared(plan) => plan.activate(),
            Self::Published(_) => Ok(()),
        }
    }

    pub(crate) fn abort(self) -> Result<()> {
        if let Self::Published(Published { install, observed }) = self {
            let _lock = install.install_lock(true)?;
            let mut state = install.selection()?;
            if state == observed && state.pending.is_some() && state.stable == install.running {
                state.pending = None;
                install.write(&state)?;
            } else if state.pending.is_none()
                && state.stable == *observed.selected()
                && state.previous.as_ref() == Some(&install.running)
            {
                state.stable = install.running.clone();
                state.previous = None;
                install.write(&state)?;
            }
        }
        Ok(())
    }
}

fn probe(directory: &Path, version: &str, image: bool) -> Result<()> {
    use tokio::io::AsyncReadExt;

    let bin = directory.join("bin");
    let executable = bin.join(program("rustmaid"));
    let mut command = tokio::process::Command::new(&executable);
    command
        .env_clear()
        .current_dir(bin)
        .args(if image {
            &[IMAGE_PROBE][..]
        } else {
            &[CHILD, "--version"][..]
        })
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    for key in ["SystemRoot", "WINDIR"] {
        if let Some(value) = env::var_os(key) {
            command.env(key, value);
        }
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut child = command
                .spawn()
                .with_context(|| format!("preflight {}", executable.display()))?;
            let mut stdout = child
                .stdout
                .take()
                .context("missing preflight output")?
                .take(513);
            let mut bytes = Vec::new();
            let probe = async {
                stdout.read_to_end(&mut bytes).await?;
                ensure!(bytes.len() <= 512, "oversized RustMaid preflight response");
                ensure!(
                    child.wait().await?.success(),
                    "RustMaid launch protocol preflight failed"
                );
                ensure!(
                    std::str::from_utf8(&bytes)?.trim_end() == format!("rustmaid {version}"),
                    "unexpected RustMaid preflight version"
                );
                Ok(())
            };
            let result = tokio::time::timeout(Duration::from_secs(15), probe)
                .await
                .context("timed out checking RustMaid launch protocol")
                .and_then(|r| r);
            if result.is_err() {
                let _ = child.kill().await;
            }
            result
        })
}

fn stage(
    install: Installation,
    worker: Option<&Path>,
    rollback: bool,
    force: bool,
) -> Result<Update> {
    #[cfg(target_os = "linux")]
    if install.base == Path::new("/opt/rustmaid")
        && update_state_root(&install.base)? == install.base
        && (Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists())
    {
        return Err(Deployment(CONTAINER).into());
    }
    install.check_base()?;
    install.check_worker(worker)?;
    if !rollback {
        ensure!(
            install.has_legacy(&Slot::Bundled)? && install.has_legacy(&install.running)?,
            Deployment(EXTERNAL)
        );
    }
    require_writable(&prepare_state_root(&install.base)?)?;
    let update = stage_with(install, rollback, |base, current, legacy| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(rustmaid_self_update::prepare(base, current, legacy, force))
    });
    match update {
        Err(error) if public_error(&error) == BUSY => Ok(Update::InProgress),
        other => other,
    }
}

fn stage_with<F>(install: Installation, rollback: bool, fetch: F) -> Result<Update>
where
    F: FnOnce(&Path, &Path, bool) -> Result<Prepared>,
{
    let lock = install.lock()?;
    let mut next = install.selection()?;
    let current = next.selected().clone();
    let store = update_state_root(&install.base)?.join(STORE);
    require_writable(&store)?;
    if !rollback {
        require_writable(&store.join("versions"))?;
    }
    if metadata(&store.join(INDEX))?.is_some() {
        OpenOptions::new()
            .write(true)
            .open(store.join(INDEX))
            .context(Deployment(PERMISSION))?;
    }
    let bundled_legacy = install.has_legacy(&Slot::Bundled)?;
    let (slot, tag) = if rollback {
        if next.pending.is_some() && next.pending != next.previous {
            next.previous = None;
            (
                next.stable.clone(),
                install.release(&next.stable)?.1.version,
            )
        } else {
            let Some(slot) = &next.previous else {
                return Ok(Update::Current(install.release(&current)?.1.version));
            };
            (slot.clone(), install.release(slot)?.1.version)
        }
    } else {
        if install.running != current {
            // Another updater has already selected a replacement for this process.
            return Ok(Update::Current(install.release(&current)?.1.version));
        }
        let (directory, _) = install.release(&current)?;
        let legacy = install.has_legacy(&current)? || bundled_legacy;
        if legacy {
            let python = store.join("python");
            if metadata(&python)?.is_some() {
                require_writable(&python)?;
            }
        }
        match fetch(&install.base, &directory, legacy)? {
            Prepared::Current { tag } => return Ok(Update::Current(tag)),
            Prepared::Ready {
                tag,
                commit,
                directory,
            } => {
                let slot = Slot::Version(commit);
                ensure!(
                    directory == slot.directory(&install.base)?,
                    "release preparer returned an unexpected directory"
                );
                (slot, tag)
            }
        }
    };
    if current == slot {
        return Ok(Update::Current(tag));
    }
    let (candidate, release) = install.release(&slot)?;
    let candidate_worker = install.has_legacy(&slot)?;
    ensure!(
        candidate_worker || !bundled_legacy,
        "release lacks the paired Python worker"
    );
    install.executable(&slot)?;
    if rollback && candidate_worker && slot != Slot::Bundled {
        // Each managed legacy release owns its verified site-packages tree.
        // Recheck the selected layer without changing the instance venv or
        // requiring its pins to match an unrelated earlier release.
        let abi_file = candidate.join("legacy/PYTHON-ABI.txt");
        trusted(&abi_file, false)?;
        let mut abi = String::new();
        File::open(abi_file)?.take(257).read_to_string(&mut abi)?;
        ensure!(abi.len() <= 256, Deployment(LEGACY_ENV));
        rustmaid_self_update::legacy_site_packages(
            &candidate.join("bin").join(program("pagermaid-legacy-host")),
            abi.trim(),
        )
        .context(Deployment(LEGACY_ENV))?
        .context(Deployment(LEGACY_ENV))?;
    }
    // The release preparer checks both the main executable and its Python worker. Also
    // require the new binary to understand this launcher's handoff protocol.
    probe(
        &candidate,
        &release.version,
        update_state_root(&install.base)? != install.base,
    )?;
    next.pending = (slot != next.stable).then_some(slot);
    Ok(Update::Ready(Plan {
        install,
        _lock: lock,
        next,
        tag,
        target_commit: release.commit,
    }))
}

pub(crate) fn cli(worker: Option<&Path>, rollback: bool) -> Result<()> {
    match stage(Installation::current()?, worker, rollback, false)? {
        Update::Current(tag) => println!("RustMaid {} is already selected.", display_tag(&tag)),
        Update::InProgress => println!("{BUSY}"),
        Update::Ready(plan) => {
            let tag = display_tag(&plan.tag).to_owned();
            plan.activate()?;
            println!(
                "Selected RustMaid {tag}. Running managed accounts using this installation will restart."
            );
        }
    }
    Ok(())
}

pub(crate) fn prepare_live(worker: Option<&Path>, force: bool) -> Result<Update> {
    let install = Installation::current()?;
    if LIVE.get().is_none() {
        install.check_base()?;
        install.check_worker(worker)?;
        bail!(Deployment(OFFLINE));
    }
    stage(install, worker, false, force)
}

pub(crate) async fn changed() -> Result<Switch> {
    let Some(install) = LIVE.get() else {
        return std::future::pending().await;
    };
    let mut previous_error = String::new();
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let read = tokio::task::spawn_blocking(move || -> Result<Option<Selection>> {
            let state = install.selection()?;
            if state.selected() == &install.running {
                return Ok(None);
            }
            if let Err(error) = install.executable(state.selected()) {
                if state.stable == install.running {
                    install.reject_trial(&state)?;
                }
                return Err(error);
            }
            Ok(Some(state))
        })
        .await?;
        match read {
            Ok(Some(observed)) => {
                return Ok(Switch::Published(Published {
                    install: install.clone(),
                    observed,
                }))
            }
            Ok(None) => previous_error.clear(),
            Err(error) => {
                let message = format!("{error:#}");
                if message != previous_error {
                    eprintln!("Ignoring unusable release selection: {message}");
                    previous_error = message;
                }
            }
        }
    }
}

pub(crate) async fn needs_legacy_worker() -> Result<bool> {
    let install = LIVE.get().context("missing running release")?;
    tokio::task::spawn_blocking(move || install.has_legacy(&install.running)).await?
}

/// A chat success is valid only for the release the live child is actually
/// running after its trial was confirmed. Disabled/unmanaged runs cannot attest.
pub(crate) async fn confirmed_running_commit() -> Result<Option<String>> {
    let Some(install) = LIVE.get() else {
        return Ok(None);
    };
    if awaiting_confirmation() {
        return Ok(None);
    }
    tokio::task::spawn_blocking(move || {
        let selection = install.selection()?;
        if selection.pending.is_some() || selection.stable != install.running {
            return Ok(None);
        }
        let commit = install.release(&install.running)?.1.commit;
        Ok(valid_commit(&commit).then_some(commit))
    })
    .await?
}

pub(crate) async fn ready() -> Result<()> {
    let Some(install) = LIVE.get() else {
        return Ok(());
    };
    loop {
        let result = tokio::task::spawn_blocking(move || install.confirm_running()).await?;
        match result {
            Err(error) if public_error(&error) == BUSY => {
                tokio::time::sleep(Duration::from_millis(250)).await
            }
            other => {
                other?;
                break;
            }
        }
    }
    TRIAL.store(false, Ordering::Release);
    Ok(())
}

fn is_service(cli: &Cli) -> bool {
    matches!(cli.command, None | Some(Operation::Run(_)))
}

pub(crate) fn entry() -> Result<Cli> {
    let mut args: Vec<OsString> = env::args_os().collect();
    if args.len() == 2 && args[1] == IMAGE_PROBE {
        // A pre-container updater understands CHILD --version but cannot recover
        // its immutable base from an external slot. Reject it before activation.
        let install = Installation::current()?;
        ensure!(
            update_state_root(&install.base)? != install.base,
            "not a managed image release"
        );
        install.release(&install.running)?;
        println!("rustmaid {}", pagermaid_model::VERSION);
        std::process::exit(0);
    }
    if args.get(1).is_some_and(|a| a == CHILD) {
        args.remove(1);
        let mut cli = Cli::parse_from(args);
        let install = Installation::current()?;
        // Never let inherited argv or an environment setting override the pair
        // chosen by the stable launcher in this account process.
        install.release(&install.running)?;
        install.check_worker(cli.legacy_host.as_deref())?;
        if cli.legacy_host.is_some() {
            ensure!(install.has_legacy(&install.running)?, Deployment(EXTERNAL));
            cli.legacy_host = None;
        }
        if is_service(&cli) {
            TRIAL.store(
                install.selection()?.pending.as_ref() == Some(&install.running),
                Ordering::Release,
            );
            LIVE.set(install)
                .map_err(|_| anyhow!("duplicate release supervisor"))?;
        }
        return Ok(cli);
    }
    // Minimal root filesystems need not mount /proc. Ordinary commands still work;
    // only the updater and its private child require an OS-verified executable.
    let Ok(exe) = env::current_exe() else {
        return Ok(Cli::parse_from(args));
    };
    let Some(install) = Installation::locate(&exe)? else {
        return Ok(Cli::parse_from(args));
    };
    let parsed = Cli::try_parse_from(&args).ok();
    let service = parsed.as_ref().is_some_and(is_service);
    if parsed
        .as_ref()
        .is_some_and(|cli| matches!(cli.command, Some(Operation::CommandSnapshot)))
    {
        // The old account's private backup pipe always uses its exact producer.
        return Ok(Cli::parse_from(args));
    }
    if !service && install.running != Slot::Bundled {
        // Executing an immutable version directly is also how the preparer
        // probes a candidate and an existing account starts its backup reader.
        return Ok(Cli::parse_from(args));
    }
    // Check the OS-reported executable path as well as the resolved package.
    // An untrusted junction must not redirect a privileged launcher to another install.
    if let Err(error) = trusted(&exe, false).and_then(|()| install.check_base()) {
        if install.running != Slot::Bundled {
            return Err(error);
        }
        // An already-running original binary may still be used in a source
        // deployment or on an unsupported filesystem. Ignore every pointer.
        if service {
            eprintln!("Installation cannot use self-update: {error:#}");
        }
        return Ok(Cli::parse_from(args));
    }
    let selected = install.selection()?;
    if !service
        && (selected.selected() == &Slot::Bundled
            || parsed.as_ref().is_some_and(|cli| {
                matches!(cli.command, Some(Operation::Update { rollback: true }))
            }))
    {
        return Ok(Cli::parse_from(args));
    }
    if let Err(error) =
        install.check_worker(parsed.as_ref().and_then(|cli| cli.legacy_host.as_deref()))
    {
        if service && install.running == Slot::Bundled && selected == Selection::default() {
            // Existing external-worker deployments can still run their original
            // binary. They must pair the installation before a managed update.
            eprintln!("Managed RustMaid updates unavailable: {error:#}");
            return Ok(Cli::parse_from(args));
        }
        return Err(error);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let code = supervise_releases(&install, service, |executable, trial| {
        let mut command = tokio::process::Command::new(executable);
        // The validated override is only a reference to a paired binary. An
        // inherited value pointing at the old slot must never select its worker.
        command
            .arg(CHILD)
            .args(&args[1..])
            .env_remove("PAGERMAID_LEGACY_HOST");
        runtime.block_on(wait_child(command, trial))
    })?;
    std::process::exit(code)
}

enum ChildExit {
    RequestedStop,
    Finished(i32),
}

async fn wait_child(
    mut command: tokio::process::Command,
    trial: Option<(Installation, Selection)>,
) -> Result<ChildExit> {
    // Preserve argv, cwd and all three stdio handles (including foreground
    // Telegram sign-in). Forward a supervisor-only systemd/Docker SIGTERM.
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut child = command
        .kill_on_drop(true)
        .spawn()
        .context("start selected RustMaid process")?;
    let signal = async {
        #[cfg(unix)]
        tokio::select! { result = tokio::signal::ctrl_c() => result, _ = term.recv() => Ok(()) }
        #[cfg(not(unix))]
        tokio::signal::ctrl_c().await
    };
    // A replacement for an already running account must reach Web, account
    // and worker readiness. A fresh foreground sign-in has no such deadline.
    let startup = async {
        if let Some((install, selection)) = trial {
            tokio::time::sleep(Duration::from_secs(180)).await;
            if tokio::task::spawn_blocking(move || install.reject_trial(&selection)).await?? {
                return Ok::<(), anyhow::Error>(());
            }
        }
        std::future::pending().await
    };
    tokio::select! {
        status = child.wait() => Ok(ChildExit::Finished(status?.code().unwrap_or(1))),
        result = startup => {
            result?;
            eprintln!("RustMaid release startup timed out. Restored the previous selection.");
            // The child's regular selection watcher now drains the failed slot.
            if tokio::time::timeout(Duration::from_secs(40), child.wait()).await.is_err() {
                child.kill().await.context("reap unresponsive replacement before rollback")?;
            }
            Ok(ChildExit::Finished(RELAUNCH))
        }
        result = signal => {
            result?;
            #[cfg(unix)]
            if let Some(pid) = child.id() {
                unsafe extern "C" { fn kill(pid: i32, signal: i32) -> i32; }
                // This is our unreaped child. SIGTERM is 15 on supported Unix targets.
                unsafe { kill(pid.try_into()?, 15); }
            }
            // Windows console interrupts go to both processes in their shared group.
            if tokio::time::timeout(Duration::from_secs(40), child.wait()).await.is_err() {
                child.kill().await.context("stop RustMaid after shutdown timeout")?;
            }
            Ok(ChildExit::RequestedStop)
        }
    }
}

fn supervise_releases(
    install: &Installation,
    service: bool,
    mut start: impl FnMut(&Path, Option<(Installation, Selection)>) -> Result<ChildExit>,
) -> Result<i32> {
    let mut replacing_live_service = false;
    loop {
        let state = install.selection()?;
        let selected = state.selected();
        let trial = (replacing_live_service && state.pending.is_some())
            .then(|| (install.clone(), state.clone()));
        let child = install
            .executable(selected)
            .and_then(|exe| start(&exe, trial));
        match child {
            Ok(ChildExit::RequestedStop) => return Ok(0),
            Ok(ChildExit::Finished(RELAUNCH)) if service => {
                // Only a drained account may select another version. A trial
                // that immediately requests another launch is not yet healthy.
                if install.reject_trial(&state)? {
                    eprintln!("RustMaid requested another launch before becoming ready; restarting the previous release.");
                }
                replacing_live_service = true;
                continue;
            }
            Ok(ChildExit::Finished(code)) => {
                if service
                    && code != 0
                    && state.pending.is_some()
                    && install.reject_trial(&state)?
                {
                    eprintln!("RustMaid startup failed ({code}); restarting the previous release.");
                    continue;
                }
                return Ok(code);
            }
            Err(error) if service && state.pending.is_some() && install.reject_trial(&state)? => {
                eprintln!("RustMaid switch failed: {error:#}. Restarting the previous release.");
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::instance::Instance;
    use serde_json::json;
    use std::{process::Command, time::Instant};

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    pub(crate) struct Fixture {
        _work: tempfile::TempDir,
        base: PathBuf,
        #[cfg(windows)]
        private: Option<PathBuf>,
    }

    #[cfg(windows)]
    impl Drop for Fixture {
        fn drop(&mut self) {
            if let Some(dir) = self.private.take() {
                let _ = fs::remove_dir_all(dir);
            }
        }
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let work = tempfile::Builder::new()
                .prefix("rustmaid-update-test-")
                .tempdir()?;
            let base = work.path().canonicalize()?.join("install");
            #[cfg(windows)]
            let (base, private) = if rustmaid_self_update::check_trusted_path(work.path()).is_ok() {
                (base, None)
            } else {
                // A shared TEMP tree with a writable ancestor is intentionally
                // rejected by production. Make a separate, owner-only temporary
                // fixture on the system drive, with its ACL set at creation.
                use pagermaid_backup::legacy::windows_security::{
                    create_directory, Local, DIRECTORY_DACL,
                };
                let system = PathBuf::from(
                    env::var_os("SystemRoot").context("missing Windows system root")?,
                );
                let path = system
                    .ancestors()
                    .last()
                    .unwrap()
                    .join(work.path().file_name().unwrap());
                create_directory(&path, &Local::descriptor(DIRECTORY_DACL)?)?;
                (path.canonicalize()?.join("install"), Some(path))
            };
            let fixture = Self {
                _work: work,
                base,
                #[cfg(windows)]
                private,
            };
            fs::create_dir(&fixture.base)?;
            fixture.release(&fixture.base, "", "1.0.0")?;
            Ok(fixture)
        }

        fn install(&self) -> Installation {
            Installation {
                base: self.base.clone(),
                running: Slot::Bundled,
            }
        }
        fn release(&self, directory: &Path, commit: &str, version: &str) -> Result<()> {
            fs::create_dir_all(directory.join("bin"))?;
            fs::write(
                directory.join("RELEASE-INFO.json"),
                serde_json::to_vec(&json!({
                    "schema":1,"repository":REPO,"target":"local-fixture","commit":commit,"version":version,"flavor":"core"
                }))?,
            )?;
            let executable = directory.join("bin").join(program("rustmaid"));
            fs::write(&executable, fixture_program())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(executable, fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
        fn candidate(&self) -> Result<PathBuf> {
            let slot = Slot::Version(COMMIT.into()).directory(&self.base)?;
            self.release(&slot, COMMIT, "2.0.0")?;
            Ok(slot)
        }
    }

    pub(crate) fn plan_for_delivery() -> Result<(Fixture, Plan)> {
        let fixture = Fixture::new()?;
        let candidate = fixture.candidate()?;
        let Update::Ready(plan) =
            stage_with(fixture.install(), false, |_, _, _| Ok(prepared(candidate)))?
        else {
            bail!("missing fixture update");
        };
        Ok((fixture, plan))
    }

    fn prepared(directory: PathBuf) -> Prepared {
        Prepared::Ready {
            tag: "build-0123456789ab".into(),
            commit: COMMIT.into(),
            directory,
        }
    }

    #[test]
    fn failed_and_duplicate_preparations_preserve_selection() -> Result<()> {
        let fixture = Fixture::new()?;
        let install = fixture.install();
        let candidate = fixture.candidate()?;
        assert!(stage_with(install.clone(), false, |_, _, _| anyhow::bail!(
            "synthetic download failure"
        ))
        .is_err());
        assert_eq!(install.selection()?, Selection::default());
        let Update::Ready(plan) = stage_with(install.clone(), false, |base, current, legacy| {
            assert_eq!(base, fixture.base);
            assert_eq!(current, base);
            assert!(!legacy);
            Ok(prepared(candidate.clone()))
        })?
        else {
            panic!("missing update plan")
        };
        assert_eq!(install.selection()?, Selection::default());
        assert_eq!(public_error(&install.lock().unwrap_err()), BUSY);
        drop(plan);
        assert_eq!(install.selection()?, Selection::default());
        let Update::Ready(plan) =
            stage_with(install.clone(), false, |_, _, _| Ok(prepared(candidate)))?
        else {
            panic!()
        };
        plan.activate()?;
        let selected = install.selection()?;
        assert_eq!(selected.pending, Some(Slot::Version(COMMIT.into())));
        // A failed replay or diagnostic cannot roll back a live installation.
        assert!(
            supervise_releases(&install, false, |_, _| bail!("offline executable error")).is_err()
        );
        assert_eq!(install.selection()?, selected);
        assert!(matches!(
            stage_with(install.clone(), false, |_, _, _| panic!(
                "duplicate download while switching"
            ))?,
            Update::Current(_)
        ));
        assert!(install.reject_trial(&selected)?);
        assert_eq!(install.selection()?, Selection::default());

        let foreign = fixture._work.path().join(program("pagermaid-legacy-host"));
        fs::write(&foreign, b"external")?;
        assert_eq!(
            public_error(&install.check_worker(Some(&foreign)).unwrap_err()),
            EXTERNAL
        );
        fs::write(
            install.base.join(STORE).join(INDEX),
            serde_json::to_vec(&Selection {
                pending: Some(Slot::Version("../elsewhere".into())),
                ..Default::default()
            })?,
        )?;
        assert!(install.selection().is_err());
        Ok(())
    }

    #[test]
    fn core_only_installation_requires_one_time_migration_without_altering_state() -> Result<()> {
        let fixture = Fixture::new()?;
        let install = fixture.install();
        let error = stage(install.clone(), None, false, false)
            .err()
            .context("expected migration guard")?;
        assert_eq!(public_error(&error), EXTERNAL);
        assert_eq!(install.selection()?, Selection::default());
        assert!(!install.base.join(STORE).exists());
        Ok(())
    }

    #[test]
    fn an_installed_legacy_host_requires_the_matching_worker_in_each_selected_slot() -> Result<()> {
        let fixture = Fixture::new()?;
        let install = fixture.install();
        let candidate = fixture.candidate()?;
        let pair = |dir: &Path| -> Result<PathBuf> {
            let mut info: serde_json::Value = small_json(&dir.join("RELEASE-INFO.json"))?;
            info["flavor"] = "legacy".into();
            fs::create_dir(dir.join("legacy"))?;
            fs::write(
                dir.join("legacy/RELEASE-INFO.json"),
                serde_json::to_vec(&info)?,
            )?;
            let worker = dir.join("bin").join(program("pagermaid-legacy-host"));
            fs::write(&worker, b"paired worker fixture")?;
            Ok(worker)
        };
        let current = pair(&install.base)?;
        install.check_worker(Some(&current))?;
        let missing = stage_with(install.clone(), false, |_, _, legacy| {
            assert!(legacy);
            Ok(prepared(candidate.clone()))
        });
        assert!(missing.is_err());
        assert_eq!(install.selection()?, Selection::default());
        let worker = pair(&candidate)?;
        install.check_worker(Some(&worker))?;
        let Update::Ready(plan) = stage_with(install.clone(), false, |_, _, legacy| {
            assert!(legacy);
            Ok(prepared(candidate))
        })?
        else {
            panic!("expected paired release");
        };
        plan.activate()?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn writable_or_linked_release_members_cannot_be_executed() -> Result<()> {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let fixture = Fixture::new()?;
        let release = fixture.candidate()?;
        let install = fixture.install();
        let slot = Slot::Version(COMMIT.into());
        fs::set_permissions(&release, fs::Permissions::from_mode(0o555))?;
        assert_eq!(
            public_error(&require_writable(&release).unwrap_err()),
            PERMISSION
        );
        fs::set_permissions(&release, fs::Permissions::from_mode(0o700))?;
        let lib = release.join("bin/untrusted-library.so");
        fs::write(&lib, b"untrusted")?;
        fs::set_permissions(&lib, fs::Permissions::from_mode(0o666))?;
        assert!(install.executable(&slot).is_err());
        fs::remove_file(&lib)?;
        symlink(fixture._work.path(), &lib)?;
        assert!(install.executable(&slot).is_err());
        Ok(())
    }

    fn fixture_program() -> &'static [u8] {
        static BIN: OnceLock<Vec<u8>> = OnceLock::new();
        BIN.get_or_init(|| {
            // Windows CI compiles the fixture before dropping runner privileges.
            #[cfg(windows)]
            if let Some(path) = env::var_os("RUSTMAID_TEST_UPDATE_FIXTURE_BIN") {
                return fs::read(path).expect("read the precompiled update fixture");
            }
            let temp = tempfile::tempdir().unwrap();
            let src = temp.path().join("account_fixture.rs");
            let exe = temp.path().join(program("account_fixture"));
            fs::write(
                &src,
                include_str!("../../../rust-tests/self-update-fixture.rs"),
            )
            .unwrap();
            let rustc = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
            let status = Command::new(rustc)
                .arg(&src)
                .args(["--edition=2021", "-C", "debuginfo=0"])
                .arg("-o")
                .arg(&exe)
                .status()
                .unwrap();
            assert!(status.success());
            fs::read(exe).unwrap()
        })
    }

    #[test]
    fn replacement_process_reuses_argv_root_and_locks_and_failed_boot_restores_previous_release(
    ) -> Result<()> {
        for fail in [false, true] {
            let fixture = Fixture::new()?;
            let install = fixture.install();
            let candidate = fixture.candidate()?;
            let instance = fixture._work.path().join("separate account");
            drop(Instance::open(&instance)?);
            fs::write(instance.join("data/sentinel"), b"preserved")?;
            if fail {
                fs::write(instance.join("reject-startup"), b"")?;
            }
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            std::thread::scope(|scope| -> Result<()> {
                let updater = scope.spawn(|| -> Result<()> {
                    let since = Instant::now();
                    while !instance.join("trace").is_file() {
                        ensure!(
                            since.elapsed() < Duration::from_secs(15),
                            "fixture account did not start"
                        );
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    assert!(Instance::acquire(&instance).is_err());
                    let Update::Ready(plan) =
                        stage_with(install.clone(), false, |_, _, _| Ok(prepared(candidate)))?
                    else {
                        panic!()
                    };
                    plan.activate()?;
                    fs::write(instance.join("allow-handoff"), b"")?;
                    Ok(())
                });
                let exit = supervise_releases(&install, true, |exe, trial| {
                    let mut child = tokio::process::Command::new(exe);
                    child
                        .args([CHILD, "--root"])
                        .arg(&instance)
                        .arg("run")
                        .env("PAGERMAID_ROOT", &instance);
                    runtime.block_on(wait_child(child, trial))
                })?;
                updater.join().unwrap()?;
                assert_eq!(exit, 0);
                Ok(())
            })?;
            let trace = fs::read_to_string(instance.join("trace"))?;
            let (pids, slots): (std::collections::HashSet<_>, Vec<_>) =
                trace.lines().map(|l| l.split_once(' ').unwrap()).unzip();
            if fail {
                assert_eq!(slots, ["install", COMMIT, "install"]);
                assert_eq!(install.selection()?, Selection::default());
            } else {
                assert_eq!(slots, ["install", COMMIT]);
                let promoted = Installation {
                    running: Slot::Version(COMMIT.into()),
                    ..install.clone()
                };
                promoted.confirm_running()?;
                assert_eq!(install.selection()?.previous, Some(Slot::Bundled));
                let Update::Ready(revert) = stage_with(promoted, true, |_, _, _| {
                    panic!("rollback downloaded an archive")
                })?
                else {
                    panic!()
                };
                revert.activate()?;
                assert_eq!(install.selection()?.pending, Some(Slot::Bundled));
                install.confirm_running()?;
                assert_eq!(install.selection()?, Selection::default());
                assert!(matches!(
                    stage_with(install.clone(), true, |_, _, _| panic!())?,
                    Update::Current(_)
                ));
            }
            assert_eq!(pids.len(), slots.len());
            assert_eq!(fs::read(instance.join("data/sentinel"))?, b"preserved");
            drop(Instance::acquire(&instance)?);
        }
        Ok(())
    }
}
