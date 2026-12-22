use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};

use crate::baseline::{Reference, References};

pub type Evidence = BTreeMap<String, BTreeMap<String, Reading>>;

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reading {
    Resolved { value: Value },
    Missing { error: String },
    LookupError { error: String },
    InspectionError { error: String },
}

#[derive(Deserialize)]
pub struct DialectProbe {
    pub sdk_file: PathBuf,
    pub sdk_version: String,
    pub groups: Evidence,
}

#[derive(Deserialize)]
struct Observations<T> {
    pid: u32,
    python: String,
    platform: String,
    dialects: BTreeMap<String, T>,
}

pub struct Run<T = DialectProbe> {
    pub runtime: Value,
    pub dialects: BTreeMap<String, T>,
    registrations: Vec<Registration>,
}

impl<T> Run<T> {
    pub fn registrations_for(&self, dialect: &str) -> Vec<Value> {
        let name = format!("compat_probe_{dialect}");
        self.registrations
            .iter()
            .filter(|r| r.plugin == name)
            .map(|r| json!({"dialect":r.dialect, "command":r.command, "kind":r.kind}))
            .collect()
    }
}

fn stage(root: &Path, plugin: &str) -> Result<PathBuf> {
    let support = root.join("audit");
    fs::create_dir(&support)?;
    fs::create_dir(root.join("data"))?;
    fs::create_dir(root.join("plugins"))?;
    fs::write(
        support.join("sitecustomize.py"),
        include_str!("../fixtures/sitecustomize.py"),
    )?;
    fs::write(root.join("data/config.yml"),
        "redis: null\nallow_analytic: false\nerror_report: false\nweb_interface:\n  enable: false\n")?;
    let mut origins = BTreeMap::new();
    for dialect in ["pyro", "modify"] {
        let stem = format!("compat_probe_{dialect}");
        let source = format!("DIALECT = {dialect:?}\n{plugin}");
        fs::write(root.join("plugins").join(format!("{stem}.py")), source)?;
        origins.insert(stem, dialect);
    }
    fs::write(
        root.join("data/plugin_dialects.json"),
        serde_json::to_vec(&origins)?,
    )?;
    Ok(support)
}

fn worker_command(exe: &Path, root: &Path, support: &Path) -> Result<Command> {
    let mut cmd = Command::new(exe);
    cmd.arg("--root").arg(root).current_dir(root).env_clear();
    for name in [
        "PATH",
        "PATHEXT",
        "SystemRoot",
        "SystemDrive",
        "ComSpec",
        "WINDIR",
        "PROCESSOR_ARCHITECTURE",
        "NUMBER_OF_PROCESSORS",
        "LANG",
        "LC_ALL",
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
        "PYTHONHOME",
        "VIRTUAL_ENV",
    ] {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    for name in [
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "TEMP",
        "TMP",
        "TMPDIR",
    ] {
        cmd.env(name, root);
    }
    cmd.env("PYTHONPATH", support)
        .env("PYTHONNOUSERSITE", "1")
        .env("PYTHONSAFEPATH", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONUTF8", "1")
        .env("PYTHONFAULTHANDLER", "1")
        .stdin(Stdio::piped())
        // Separate files prevent filled pipes from stalling startup or shutdown.
        .stdout(File::create(support.join("stdout"))?)
        .stderr(File::create(support.join("stderr"))?);
    Ok(cmd)
}

fn diagnostic(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let bytes = file.metadata()?.len();
    let offset = bytes.saturating_sub(16384);
    file.seek(SeekFrom::Start(offset))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    let prefix = if offset > 0 {
        "[earlier output omitted]\n"
    } else {
        ""
    };
    Ok(format!(
        "{prefix}{}",
        String::from_utf8_lossy(&tail).trim_end()
    ))
}

fn run_child(command: &mut Command, timeout: Duration) -> Result<(u32, ExitStatus)> {
    let mut child = command.spawn().context("launch pagermaid-legacy-host")?;
    let pid = child.id();
    // EOF is the normal host shutdown request. The fixtures finish or schedule
    // their local measurements during discovery, before the host starts reading requests.
    drop(child.stdin.take());
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok((pid, status));
        }
        if start.elapsed() >= timeout {
            if let Err(error) = child.kill() {
                if child.try_wait()?.is_none() {
                    return Err(error).context("terminate timed-out worker");
                }
            }
            child.wait().context("reap timed-out worker")?;
            bail!(
                "legacy worker timed out after {} seconds",
                timeout.as_secs()
            );
        }
        thread::sleep(Duration::from_millis(25));
    }
}

#[derive(Deserialize)]
struct Registration {
    plugin: String,
    handler: String,
    dialect: String,
    command: Option<String>,
    kind: String,
}

fn registrations(bytes: &[u8]) -> Result<Vec<Registration>> {
    // Reject an extra frame (including an RPC or an error), even following ready.
    let line = bytes
        .strip_suffix(b"\n")
        .context("missing LF-terminated worker frame")?;
    ensure!(
        !line.contains(&b'\n'),
        "expected a single protocol frame on worker stdout"
    );
    let frame: Value = serde_json::from_slice(line)
        .context("expected exactly one ready frame on worker stdout")?;
    ensure!(frame["type"] == "ready", "unexpected worker frame: {frame}");
    let rows: Vec<Registration> = serde_json::from_value(frame["registrations"].clone())
        .context("invalid ready registrations")?;
    let mut ids = BTreeSet::new();
    for row in &rows {
        ensure!(
            matches!(
                row.plugin.as_str(),
                "compat_probe_pyro" | "compat_probe_modify"
            ),
            "unexpected plugin in ready registrations: {}",
            row.plugin
        );
        ensure!(
            !row.handler.is_empty() && ids.insert((&row.plugin, &row.handler)),
            "empty or duplicate handler for {}",
            row.plugin
        );
    }
    Ok(rows)
}

fn collect<T: DeserializeOwned>(
    exe: &Path,
    root: &Path,
    support: &Path,
    timeout: Duration,
) -> Result<Run<T>> {
    let mut command = worker_command(exe, root, support)?;
    let completion = run_child(&mut command, timeout);
    let stderr = diagnostic(&support.join("stderr"))?;
    let read = || -> Result<Run<T>> {
        let (pid, status) = completion?;
        ensure!(status.success(), "legacy worker exited with {status}");
        let blocked = support.join("blocked-events.txt");
        if blocked.try_exists()? {
            bail!(
                "offline guard recorded blocked operations: {}",
                fs::read_to_string(blocked)?.trim()
            );
        }
        let stdout = support.join("stdout");
        ensure!(
            fs::metadata(&stdout)?.len() <= 1024 * 1024,
            "oversized worker response"
        );
        let rows = registrations(&fs::read(stdout)?)?;
        let path = support.join("observations.json");
        let observed: Observations<T> = serde_json::from_reader(
            File::open(&path).context("worker did not produce both plugin observations")?,
        )
        .context("invalid plugin observations")?;
        ensure!(
            observed.pid == pid,
            "fixture observations came from a different process"
        );
        ensure!(
            observed
                .dialects
                .keys()
                .map(String::as_str)
                .eq(["modify", "pyro"]),
            "expected observations from both plugin dialects"
        );
        let runtime = json!({
            "executable":exe, "pid":pid, "worker_exit_code":status.code(), "frame":"ready",
            "python":observed.python, "platform":observed.platform, "stderr":stderr,
            "blocked_python_audit_events":[],
        });
        Ok(Run {
            runtime,
            dialects: observed.dialects,
            registrations: rows,
        })
    };
    read().with_context(|| {
        let mut detail = format!("worker {}", exe.display());
        if let Ok(stdout) = diagnostic(&support.join("stdout")) {
            if !stdout.is_empty() {
                detail.push_str(&format!("\nworker stdout: {stdout}"));
            }
        }
        if !stderr.is_empty() {
            detail.push_str(&format!("\nworker stderr: {stderr}"));
        }
        detail
    })
}

pub fn run<T: DeserializeOwned>(
    exe: &Path,
    timeout: Duration,
    plugin: &str,
    prepare: impl FnOnce(&Path) -> Result<()>,
) -> Result<Run<T>> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("pagermaid-compat-audit-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let scratch = builder.tempdir().context("create private audit instance")?;
    let root = scratch.path().canonicalize()?;
    let support = stage(&root, plugin).context("stage controlled probes")?;
    prepare(&support).context("prepare compatibility measurement")?;
    let result = collect(exe, &root, &support, timeout);
    scratch.close().context("remove private audit instance")?;
    result
}

pub fn measure(
    exe: &Path,
    references: &References,
    reference_repo: &Path,
    timeout: Duration,
) -> Result<Run> {
    let mut run: Run = run(
        exe,
        timeout,
        include_str!("../fixtures/plugin.py"),
        |support| {
            fs::write(
                support.join("_compat_measure.py"),
                include_str!("../fixtures/measure.py"),
            )?;
            fs::write(
                support.join("legacy_api.py"),
                crate::oracle::read(reference_repo, crate::oracle::DESCRIPTORS)?,
            )?;
            let plan: BTreeMap<_, _> = references
                .iter()
                .map(|(d, r)| (d, Reference::plan(r)))
                .collect();
            fs::write(support.join("plan.json"), serde_json::to_vec(&plan)?)?;
            Ok(())
        },
    )?;
    for dialect in references.keys() {
        let wire = json!(run.registrations_for(dialect));
        let roles = run
            .dialects
            .get_mut(dialect)
            .context("missing dialect")?
            .groups
            .get_mut("roles")
            .context("missing roles in worker evidence")?;
        ensure!(
            roles
                .insert(
                    "worker_registrations".into(),
                    Reading::Resolved { value: wire }
                )
                .is_none(),
            "registration evidence must come from the worker's ready frame"
        );
    }
    Ok(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_or_extra_protocol_frames_are_tool_errors() {
        let ready = b"{\"type\":\"ready\",\"registrations\":[]}\n";
        let error = b"{\"type\":\"error\",\"error\":\"startup failed\"}\n";
        assert!(registrations(ready).is_ok());
        assert!(registrations(error).is_err());
        assert!(registrations(&ready[..ready.len() - 1]).is_err());
        assert!(registrations(&[ready.as_slice(), b"\n", error].concat()).is_err());
        assert!(registrations(b"{}").is_err());
    }
}
