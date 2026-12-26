mod buffer;
mod dependencies;
mod endpoint;
mod lifecycle;
mod packet_key;
mod peers;
mod protocol;
mod sdk;
mod stdio;
mod tl;
mod topic;

use std::ffi::CString;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Parser;
use pyo3::prelude::*;
use pyo3::types::PyModule;

#[derive(Parser)]
#[command(version = pagermaid_model::VERSION, about = "CPython bridge for PagerMaid legacy plugins")]
struct Args {
    /// Directory containing plugins/ and data/.
    #[arg(long)]
    root: PathBuf,
    /// Run one local archive/migration request without starting CPython.
    #[arg(long, hide = true)]
    local_files: bool,
}

fn main() -> Result<()> {
    let args = Args::parse();
    if args.local_files {
        return pagermaid_backup::legacy::serve(&args.root);
    }
    // Pinned SDKs can open SqliteDict during import, before the first Rust service lookup.
    pagermaid_sqlite::initialize()?;
    let root = args.root.canonicalize().context("open instance root")?;
    let (input, output) = stdio::isolate().context("isolate protocol streams")?;
    std::env::set_current_dir(&root)?;
    let writer = protocol::Output::new(output)?;
    let result = Python::with_gil(|py| -> PyResult<()> {
        let run = || -> PyResult<()> {
            let sys = py.import("sys")?;
            if cfg!(windows) {
                // The Python DLL can use a different CRT descriptor table from Rust.
                let os = py.import("os")?;
                os.call_method1("dup2", (2, 1))?;
                let null =
                    os.call_method1("open", (os.getattr("devnull")?, os.getattr("O_RDONLY")?))?;
                os.call_method1("dup2", (&null, 0))?;
                os.call_method1("close", (null,))?;
            }
            sys.setattr("stdout", sys.getattr("stderr")?)?;
            let cache_tag: String = sys
                .getattr("implementation")?
                .getattr("cache_tag")?
                .extract()?;
            let platform: String = py
                .import("sysconfig")?
                .call_method0("get_platform")?
                .extract()?;
            let abi = format!("{cache_tag} {platform}");
            let exe = std::env::current_exe()?;
            let layer = py
                .allow_threads(|| rustmaid_self_update::legacy_site_packages(&exe, &abi))
                .map_err(|err| pyo3::exceptions::PyRuntimeError::new_err(format!("{err:#}")))?;
            if let Some(site) = &layer {
                // Verify and load the release's wheels before running .pth files from the
                // deployment venv. Bytecode writes would mutate the verified layer.
                sys.setattr("dont_write_bytecode", true)?;
                let directory = site.to_string_lossy();
                sys.getattr("path")?
                    .call_method1("insert", (0, directory.as_ref()))?;
                py.import("site")?
                    .call_method1("addsitedir", (directory.as_ref(),))?;
            }
            if let Some(venv) = std::env::var_os("VIRTUAL_ENV") {
                add_venv(py, Path::new(&venv), usize::from(layer.is_some()))?;
            }
            dependencies::configure(py, &root, &abi, layer.is_some())?;
            let sdk = PyModule::from_code(
                py,
                &CString::new(include_str!("../../../compat/python/sdk.py")).unwrap(),
                pyo3::ffi::c_str!("pagermaid_legacy_sdk.py"),
                pyo3::ffi::c_str!("_pagermaid_legacy_sdk"),
            )?;
            py.run(
                pyo3::ffi::c_str!(include_str!("../../../compat/python/evaluate.py")),
                Some(&sdk.dict()),
                None,
            )?;
            // Capture the SDK constructors before the first plugin can install
            // pyromod patches. Each generation attaches its own listeners.
            for (managed, base) in [("Pyro", "Client"), ("Modify", "TelegramClient")] {
                sdk.getattr(managed)?
                    .setattr("__init__", sdk.getattr(base)?.getattr("__init__")?)?;
            }
            let serve = sdk.getattr("serve")?.unbind();
            if std::env::var("PAGERMAID_LEGACY_GENERATIONS").as_deref() == Ok("1") {
                py.allow_threads(|| protocol::generations::serve(root, input, &writer, serve))
            } else {
                protocol::generations::run(
                    py,
                    &serve,
                    root,
                    protocol::generations::Input::Stdio(input),
                    writer.clone(),
                )
            }
        };
        // Display the traceback while retaining control of the worker exit status for SystemExit.
        run().inspect_err(|error| error.display(py))
    });
    // CPython objects may still hold a wire reference until interpreter exit.
    // Explicitly flush/join the protocol writer instead of relying on their drop order.
    writer.finish()?;
    Ok(result?)
}

fn add_venv(py: Python<'_>, root: &Path, position: usize) -> PyResult<()> {
    let version = py.version_info();
    let site = if cfg!(windows) {
        root.join("Lib/site-packages")
    } else {
        root.join(format!(
            "lib/python{}.{}/site-packages",
            version.major, version.minor
        ))
    };
    if !site.is_dir() {
        return Err(pyo3::exceptions::PyFileNotFoundError::new_err(format!(
            "missing virtual environment site-packages: {}",
            site.display()
        )));
    }
    // Process .pth files for editable SDK/plugin dependencies as Python normally does.
    let site = py
        .import("os.path")?
        .call_method1("abspath", (site.to_string_lossy().as_ref(),))?;
    py.import("site")?.call_method1("addsitedir", (&site,))?;
    let sys = py.import("sys")?;
    let path = sys.getattr("path")?;
    if path.contains(&site)? {
        path.call_method1("remove", (&site,))?;
    }
    path.call_method1("insert", (position, &site))?;
    let executable = root.join(if cfg!(windows) {
        "Scripts/python.exe"
    } else {
        "bin/python"
    });
    if executable.is_file() {
        sys.setattr("prefix", root.to_string_lossy().as_ref())?;
        sys.setattr("exec_prefix", root.to_string_lossy().as_ref())?;
        sys.setattr("executable", executable.to_string_lossy().as_ref())?;
    }
    Ok(())
}
