use std::{collections::BTreeMap, fs, io::Read, path::Path, process::Stdio, time::Duration};

use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::{io::AsyncReadExt, process::Command};

use crate::{
    archive::{wheel, Inventory},
    fs as install,
    release::{hex, Target, REPOSITORY},
};

#[derive(Deserialize)]
pub(crate) struct Info {
    schema: u32,
    repository: String,
    pub(crate) commit: String,
    target: String,
    pub(crate) version: String,
    flavor: String,
}

impl Info {
    pub(crate) fn read(root: &Path, target: Target, legacy: bool) -> Result<Self> {
        let dir = if legacy {
            root.join("legacy")
        } else {
            root.to_owned()
        };
        install::check_node(&dir, true)?;
        let info: Self =
            serde_json::from_slice(&install::read_small(&dir.join("RELEASE-INFO.json"), 8192)?)?;
        ensure!(
            info.schema == 1
                && info.repository == REPOSITORY
                && info.target == target.0
                && info.flavor == if legacy { "legacy" } else { "core" },
            "release metadata does not match repository, platform or flavor"
        );
        ensure!(
            info.version.len() <= 128 && semver::Version::parse(&info.version).is_ok(),
            "invalid release version"
        );
        ensure!(
            info.commit.is_empty() || hex(&info.commit, 40),
            "invalid release commit"
        );
        Ok(info)
    }
}

#[derive(Debug, PartialEq)]
struct Pin {
    version: String,
    hash: String,
}
type Pins = BTreeMap<String, Pin>;

fn distribution(name: &str) -> String {
    name.split(['.', '_', '-'])
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase()
}

fn requirements(path: &Path) -> Result<Pins> {
    let bytes = install::read_small(path, 65536)?;
    let mut pins = BTreeMap::new();
    for line in std::str::from_utf8(&bytes)?.lines() {
        let (package, hash) = line
            .split_once(" --hash=sha256:")
            .context("expected a hash-locked legacy requirement")?;
        let (name, version) = package
            .split_once("==")
            .context("expected a pinned legacy package")?;
        ensure!(
            !name.is_empty()
                && name.as_bytes()[0].is_ascii_alphanumeric()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                && !version.is_empty()
                && version
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".+_!".contains(&b))
                && hex(hash, 64),
            "invalid legacy requirement"
        );
        ensure!(
            pins.insert(
                distribution(name),
                Pin {
                    version: version.into(),
                    hash: hash.into()
                }
            )
            .is_none(),
            "duplicate legacy package pin"
        );
    }
    ensure!(
        pins.contains_key("pyrogram") && pins.contains_key("telethon"),
        "missing legacy SDK package pins"
    );
    Ok(pins)
}

pub(crate) fn abi(dir: &Path, target: Target) -> Result<()> {
    let bytes = install::read_small(&dir.join("PYTHON-ABI.txt"), 256)?;
    let contents = std::str::from_utf8(&bytes)?.trim();
    ensure!(contents == target.abi(), "legacy CPython ABI changed or does not match this platform; prepare the matching Python environment before switching");
    Ok(())
}

const MAX_METADATA: u64 = 4 * 1024 * 1024;
pub(crate) type MetadataHashes = BTreeMap<String, [u8; 32]>;

fn check_wheel(path: &Path, entries: &mut usize, expanded: &mut u64) -> Result<(String, [u8; 32])> {
    let mut zip = zip::ZipArchive::new(std::io::BufReader::new(fs::File::open(path)?))?;
    ensure!(
        !zip.is_empty() && zip.len() <= 50_000 - *entries,
        "too many wheel members"
    );
    *entries += zip.len();
    ensure!(!zip.has_overlapping_files()?, "overlapping wheel members");
    let mut seen = std::collections::BTreeSet::new();
    let mut metadata = None;
    for i in 0..zip.len() {
        let member = zip.by_index_raw(i)?;
        let raw = std::str::from_utf8(member.name_raw())?;
        let name = raw.strip_suffix('/').unwrap_or(raw);
        ensure!(
            name.len() <= 1024
                && !member.encrypted()
                && member.enclosed_name().is_some()
                && member
                    .unix_mode()
                    .is_none_or(|mode| matches!(mode & 0o170000, 0 | 0o040000 | 0o100000))
                && !member.is_symlink()
                && !name.contains(['\\', ':', '<', '>', '"', '|', '?', '*'])
                && !name.chars().any(char::is_control),
            "unsafe ZIP member in verified wheel"
        );
        for part in name.split('/') {
            let stem = part
                .split('.')
                .next()
                .unwrap_or("")
                .trim_end_matches(' ')
                .to_ascii_uppercase();
            let device = stem
                .strip_prefix("COM")
                .or_else(|| stem.strip_prefix("LPT"))
                .is_some_and(|n| {
                    matches!(
                        n,
                        "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                });
            ensure!(
                !part.is_empty()
                    && !part.ends_with(['.', ' '])
                    && !device
                    && !matches!(
                        stem.as_str(),
                        "AUX" | "CON" | "PRN" | "NUL" | "CONIN$" | "CONOUT$"
                    ),
                "unsafe wheel path component"
            );
        }
        ensure!(seen.insert(name.to_lowercase()), "conflicting wheel paths");
        let size = member.size();
        ensure!(
            size <= 256 * 1024 * 1024 && size <= (1024 * 1024 * 1024) - *expanded,
            "oversized expanded wheel"
        );
        *expanded += size;
        if let Some(dir) = raw
            .strip_suffix("/METADATA")
            .filter(|dir| !dir.contains('/') && dir.ends_with(".dist-info"))
        {
            ensure!(size <= MAX_METADATA, "oversized wheel METADATA");
            ensure!(
                metadata.replace((dir.to_owned(), i)).is_none(),
                "ambiguous wheel METADATA"
            );
        }
    }
    let (dir, index) = metadata.context("missing top-level wheel METADATA")?;
    let member = zip.by_index(index)?;
    let size = member.size();
    let mut hash = Sha256::new();
    let copied = std::io::copy(&mut member.take(MAX_METADATA + 1), &mut hash)?;
    ensure!(copied == size, "wrong expanded wheel METADATA size");
    Ok((dir, hash.finalize().into()))
}

pub(crate) fn legacy(root: &Path, inventory: &Inventory, target: Target) -> Result<MetadataHashes> {
    let new = root.join("legacy");
    abi(&new, target)?;
    let pins = requirements(&new.join("requirements.txt"))?;
    let mut wheels = BTreeMap::new();
    let mut metadata = MetadataHashes::new();
    let (mut entries, mut expanded) = (0, 0);
    for (name, member) in &inventory.files {
        let Some(name) = name.strip_prefix("legacy/wheels/") else {
            continue;
        };
        let (dir, digest) =
            check_wheel(&new.join("wheels").join(name), &mut entries, &mut expanded)
                .with_context(|| format!("inspect bundled wheel {name}"))?;
        ensure!(
            metadata.insert(dir, digest).is_none(),
            "conflicting wheel metadata directories"
        );
        let (package, version) = wheel(name).context("invalid bundled wheel")?;
        ensure!(
            target.supports_wheel(name),
            "incompatible Python ABI or platform in bundled wheel {name}"
        );
        ensure!(
            wheels
                .insert(
                    distribution(package),
                    Pin {
                        version: version.into(),
                        hash: member.hash.clone()
                    }
                )
                .is_none(),
            "multiple bundled wheels for one dependency"
        );
    }
    ensure!(
        pins == wheels,
        "legacy wheels do not match all pinned package names, versions and SHA-256 hashes"
    );
    Ok(metadata)
}

fn command(binary: &Path, scratch: &Path) -> Command {
    let mut cmd = Command::new(binary);
    cmd.env_clear()
        .current_dir(scratch)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    unsafe {
        // umask is async-signal-safe and affects only the preflight child.
        cmd.pre_exec(|| {
            libc::umask(0o077);
            Ok(())
        });
    }
    for key in ["SystemRoot", "WINDIR"] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    for key in [
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "TMP",
        "TEMP",
        "TMPDIR",
        "XDG_CACHE_HOME",
        "XDG_CONFIG_HOME",
    ] {
        cmd.env(key, scratch);
    }
    cmd
}

async fn run(mut command: Command, step: &str, seconds: u64) -> Result<Vec<u8>> {
    const LIMIT: u64 = 64 * 1024;
    let mut child = command.spawn().with_context(|| format!("launch {step}"))?;
    let mut stdout = child
        .stdout
        .take()
        .context("missing preflight output pipe")?
        .take(LIMIT + 1);
    let output = async {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).await?;
        ensure!(
            bytes.len() as u64 <= LIMIT,
            "{step} produced oversized output"
        );
        let status = child.wait().await?;
        ensure!(
            status.success(),
            "{step} failed ({status}); verify the platform and installed runtime dependencies"
        );
        Ok(bytes)
    };
    tokio::time::timeout(Duration::from_secs(seconds), output)
        .await
        .with_context(|| format!("{step} timed out"))?
}

fn worker_env(cmd: &mut Command, target: Target) -> Result<()> {
    for key in ["VIRTUAL_ENV", "PYTHONHOME"] {
        if let Some(dir) = std::env::var_os(key).filter(|s| !s.is_empty()) {
            install::check_trusted_path(Path::new(&dir))
                .with_context(|| format!("untrusted {key} in legacy runtime"))?;
            cmd.env(key, dir);
        }
    }
    if target.windows() {
        // The Windows loader needs the CPython DLL even for worker --version.
        // Give it only the verified interpreter directory, not the ambient search path.
        let dll = "python313.dll";
        let search = std::env::var_os("PATH").unwrap_or_default();
        let home = std::env::var_os("PYTHONHOME").map(std::path::PathBuf::from);
        let dll_dir = home
            .into_iter()
            .chain(std::env::split_paths(&search))
            .find(|p| install::local_absolute(p) && p.join(dll).is_file())
            .context("cannot locate the matching CPython 3.13 DLL")?;
        install::check_trusted_path(&dll_dir)?;
        install::check_trusted_path(&dll_dir.join(dll))?;
        cmd.env("PATH", dll_dir);
    } else if let Some(paths) = std::env::var_os("LD_LIBRARY_PATH").filter(|s| !s.is_empty()) {
        for dir in std::env::split_paths(&paths) {
            install::check_trusted_path(&dir)
                .context("untrusted LD_LIBRARY_PATH in legacy runtime")?;
        }
        cmd.env("LD_LIBRARY_PATH", paths);
    }
    cmd.env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONNOUSERSITE", "1")
        .env("PYTHONPATH", "")
        .env("PAGERMAID_LEGACY_STAGED_RELOAD", "1");
    Ok(())
}

async fn version(
    root: &Path,
    scratch: &Path,
    target: Target,
    legacy: bool,
    expected: &str,
) -> Result<()> {
    let mut cmd = command(&root.join(target.binary(legacy)), scratch);
    if legacy {
        worker_env(&mut cmd, target)?;
    }
    cmd.arg("--version");
    let name = if legacy {
        "pagermaid-legacy-host"
    } else {
        "rustmaid"
    };
    let out = run(cmd, &format!("{name} --version"), 30).await?;
    ensure!(
        std::str::from_utf8(&out)?.trim_end_matches(['\r', '\n']) == format!("{name} {expected}"),
        "packaged {name} --version differs from RELEASE-INFO.json"
    );
    Ok(())
}

/// Query the deployment interpreter without importing plugins, invoking pip,
/// processing the current directory, or writing bytecode. The worker then
/// performs its own complete SDK startup in an empty, disposable instance.
async fn interpreter(scratch: &Path, target: Target) -> Result<std::path::PathBuf> {
    let venv = std::env::var_os("VIRTUAL_ENV")
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from);
    let home = std::env::var_os("PYTHONHOME")
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from);
    let program = if let Some(venv) = &venv {
        venv.join(if target.windows() {
            "Scripts/python.exe"
        } else {
            "bin/python"
        })
    } else if let Some(home) = &home {
        home.join(if target.windows() {
            "python.exe"
        } else {
            "bin/python3.10"
        })
    } else {
        let name = if target.windows() {
            "python.exe"
        } else {
            "python3.10"
        };
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .filter(|p| install::local_absolute(p))
            .map(|dir| dir.join(name))
            .find(|p| p.is_file())
            .context("cannot find the matching legacy CPython interpreter")?
    };
    // A venv's bin/python is normally a symlink. Protect its parent and the
    // resolved executable; invoke the original name so CPython sees pyvenv.cfg.
    install::check_trusted_path(program.parent().context("missing interpreter directory")?)?;
    install::check_trusted_path(
        &program
            .canonicalize()
            .context("locate legacy interpreter")?,
    )?;
    let mut cmd = command(&program, scratch);
    worker_env(&mut cmd, target)?;
    cmd.args(["-I", "-B", "-X", "utf8", "-m", "sysconfig"]);
    let bytes = run(cmd, "legacy interpreter ABI check", 30).await?;
    let report = std::str::from_utf8(&bytes)?;
    let property = |key: &str| {
        report.lines().find_map(|line| {
            let (name, value) = line.trim().split_once(" = ")?;
            (name == key).then(|| value.trim_matches('"'))
        })
    };
    let (cache_tag, platform) = target
        .abi()
        .split_once(' ')
        .context("invalid release ABI")?;
    let expected_soabi = match target.0 {
        "x86_64-unknown-linux-gnu" => "cpython-310-x86_64-linux-gnu",
        "aarch64-unknown-linux-gnu" => "cpython-310-aarch64-linux-gnu",
        "x86_64-pc-windows-msvc" => "cp313-win_amd64",
        "aarch64-pc-windows-msvc" => "cp313-win_arm64",
        _ => anyhow::bail!("unsupported embedded interpreter"),
    };
    ensure!(
        report
            .lines()
            .any(|line| line == format!("Platform: \"{platform}\""))
            && property("SOABI") == Some(expected_soabi)
            && property("py_version_nodot") == cache_tag.strip_prefix("cpython-")
            && property("Py_GIL_DISABLED").is_none_or(|v| v == "0")
            && property("SIZEOF_VOID_P").is_none_or(|v| v == "8"),
        "installed interpreter does not match the release CPython ABI"
    );
    for (selected, property_name) in [(venv, "base"), (home, "installed_base")] {
        if let Some(expected) = selected {
            let actual = property(property_name).context("missing sysconfig interpreter prefix")?;
            ensure!(
                Path::new(actual).canonicalize()? == expected.canonicalize()?,
                "interpreter and worker environment prefixes differ"
            );
        }
    }
    Ok(program)
}

/// Keep the checked deployment interpreter as sys.executable for every pip
/// invocation. Windows launchers and Unix shebangs can embed this path in
/// the installed files and their RECORD hashes.
async fn installer(python: &Path, scratch: &Path, target: Target) -> Result<Command> {
    let python_command = || -> Result<Command> {
        let mut cmd = command(python, scratch);
        worker_env(&mut cmd, target)?;
        cmd.args(["-I", "-B"])
            .env(
                "PIP_CONFIG_FILE",
                if target.windows() { "nul" } else { "/dev/null" },
            )
            .env("PIP_NO_INDEX", "1");
        Ok(cmd)
    };
    let mut check = python_command()?;
    check.args(["-m", "pip", "--disable-pip-version-check", "--version"]);
    let mut pip = python_command()?;
    if let Err(unavailable) = run(check, "check deployment pip", 30).await {
        // The standard venv bootstrap uses ensurepip's bundled wheels offline.
        // Only the private tool venv receives pip. Execute its package directory
        // with the original Python so the tool path never enters the layer.
        let tools = scratch.join("installer");
        let mut bootstrap = python_command()?;
        bootstrap.args(["-m", "venv"]).arg(&tools);
        run(
            bootstrap,
            "bootstrap private pip with the local venv/ensurepip bundle",
            180,
        )
        .await
        .with_context(|| {
            format!("no usable deployment pip ({unavailable:#}) or offline bootstrap")
        })?;
        let package = tools.join(if target.windows() {
            "Lib/site-packages/pip"
        } else {
            "lib/python3.10/site-packages/pip"
        });
        install::check_trusted_path(&package.join("__main__.py"))?;
        pip.arg(package);
    } else {
        pip.args(["-m", "pip"]);
    }
    Ok(pip)
}

pub(crate) async fn install(
    root: &Path,
    layer: &Path,
    scratch: &Path,
    target: Target,
    metadata: &MetadataHashes,
) -> Result<()> {
    let docs = root.join("legacy");
    let wheels = docs.join("wheels");
    let python = interpreter(scratch, target).await?;
    let site = layer.join("site-packages");
    install::private_dir(&site)?;

    let mut pip = installer(&python, scratch, target).await?;
    pip.env("SOURCE_DATE_EPOCH", "315532800")
        .args([
            "--isolated",
            "--disable-pip-version-check",
            "--no-input",
            "--no-cache-dir",
            "install",
            "--quiet",
            "--no-index",
            "--no-deps",
            "--only-binary=:all:",
            "--require-hashes",
            "--no-compile",
            "--ignore-installed",
            "--target",
        ])
        .arg(&site)
        .arg("--find-links")
        .arg(&wheels)
        .arg("--requirement")
        .arg(docs.join("requirements.txt"));
    #[cfg(test)]
    pip.stderr(Stdio::inherit());
    run(
        pip,
        "offline install of the verified legacy wheel lock into a new private layer",
        300,
    )
    .await?;

    verify_installed_metadata(&site, metadata)
}

// pip resolves the hash-locked versions using PEP 440. The original Version
// header may preserve a different, equivalent spelling. Check the complete
// installed METADATA against the bytes from that specific verified wheel.
pub(crate) fn verify_installed_metadata(site: &Path, expected: &MetadataHashes) -> Result<()> {
    let mut count = 0;
    for entry in fs::read_dir(site)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(dir) = name.to_str().filter(|s| s.ends_with(".dist-info")) else {
            continue;
        };
        let digest = expected
            .get(dir)
            .with_context(|| format!("unexpected installed distribution {dir}"))?;
        install::check_node(&entry.path(), true)?;
        let bytes = install::read_small(&entry.path().join("METADATA"), MAX_METADATA)?;
        let actual: [u8; 32] = Sha256::digest(bytes).into();
        ensure!(
            &actual == digest,
            "installed {dir}/METADATA differs from the verified wheel"
        );
        count += 1;
    }
    ensure!(
        count == expected.len(),
        "missing verified distribution metadata in private layer"
    );
    Ok(())
}

pub(crate) async fn preflight(
    root: &Path,
    scratch: &Path,
    target: Target,
    expected: &str,
    legacy: bool,
) -> Result<()> {
    version(root, scratch, target, false, expected).await?;
    if !legacy {
        return Ok(());
    }
    version(root, scratch, target, true, expected).await?;
    let probe = scratch.join("instance");
    fs::create_dir(&probe)?;
    fs::create_dir(probe.join("data"))?;
    fs::create_dir(probe.join("plugins"))?;
    let mut cmd = command(&root.join(target.binary(true)), scratch);
    worker_env(&mut cmd, target)?;
    // Keep a real protocol pipe open until ready. NUL is not a stdio pipe on
    // Windows, and waiting for EOF measures worker shutdown instead of startup.
    cmd.arg("--root").arg(&probe).stdin(Stdio::piped());
    #[cfg(test)]
    cmd.stderr(Stdio::inherit());
    let mut child = cmd.spawn().context("launch legacy worker preflight")?;
    let mut output = Vec::new();
    let stdout = child
        .stdout
        .take()
        .context("missing worker preflight pipe")?;
    use tokio::io::{AsyncBufReadExt, BufReader};
    tokio::time::timeout(
        Duration::from_secs(90),
        BufReader::new(stdout)
            .take(65537)
            .read_until(b'\n', &mut output),
    )
    .await
    .context("legacy worker SDK startup timed out")??;
    ensure!(
        output.len() <= 65536 && output.last() == Some(&b'\n'),
        "missing or oversized legacy preflight handshake"
    );
    #[derive(Deserialize)]
    struct Ready {
        #[serde(rename = "type")]
        kind: String,
        registrations: Vec<serde_json::Value>,
        #[serde(default)]
        issues: Vec<serde_json::Value>,
    }
    let ready: Ready =
        serde_json::from_slice(&output).context("invalid legacy preflight handshake")?;
    ensure!(
        ready.kind == "ready" && ready.issues.is_empty() && ready.registrations.is_empty(),
        "legacy worker failed to start cleanly with its private SDK layer"
    );
    drop(child.stdin.take());
    match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
        Ok(status) => ensure!(
            status?.success(),
            "legacy preflight worker exited unsuccessfully"
        ),
        Err(_) => child.kill().await.context("reap legacy preflight worker")?,
    }
    Ok(())
}
