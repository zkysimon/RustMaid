//! Local v1 archive helpers and update module imports. File operations run in
//! a clean native process so inspecting an open SQLite file cannot release
//! advisory locks held by the embedded interpreter in this worker.
use std::{
    io,
    path::{Path, PathBuf},
};

use pagermaid_backup::legacy::Operation;
use pyo3::{
    exceptions::{PyFileNotFoundError, PyValueError},
    prelude::*,
    types::{PyDict, PyModule},
};

use crate::{insert_module, item, new_module};

fn file_error(error: anyhow::Error) -> PyErr {
    if let Some(cause) = error.downcast_ref::<io::Error>() {
        if let Some(code) = cause.raw_os_error() {
            return io::Error::from_raw_os_error(code).into();
        }
        return io::Error::new(cause.kind(), format!("{error:#}")).into();
    }
    PyValueError::new_err(format!("{error:#}"))
}

fn file_host() -> PyResult<PathBuf> {
    let current = std::env::current_exe()?;
    let binary = format!("pagermaid-legacy-host{}", std::env::consts::EXE_SUFFIX);
    if current
        .file_name()
        .is_some_and(|name| name == binary.as_str())
    {
        return Ok(current);
    }
    // Standalone consumers can select the same paired worker as the parent.
    let paired = std::env::var_os("PAGERMAID_LEGACY_HOST")
        .map(PathBuf::from)
        .unwrap_or_else(|| current.with_file_name(binary));
    if !paired.is_absolute() || !paired.is_file() {
        return Err(PyFileNotFoundError::new_err(
            "local archives need the paired pagermaid-legacy-host executable",
        ));
    }
    Ok(paired)
}

#[pyclass(frozen)]
struct LocalFiles {
    root: PathBuf,
}

impl LocalFiles {
    fn run(&self, py: Python<'_>, operation: Operation) -> PyResult<()> {
        let host = file_host()?;
        py.allow_threads(|| operation.run(&host, &self.root))
            .map_err(file_error)
    }
}

#[pymethods]
impl LocalFiles {
    fn make_tar_gz(
        &self,
        py: Python<'_>,
        output_filename: PathBuf,
        source_dirs: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let sources = source_dirs
            .try_iter()?
            .map(|path| path?.extract())
            .collect::<PyResult<_>>()?;
        self.run(
            py,
            Operation::Create {
                output: output_filename,
                sources,
            },
        )
    }

    fn un_tar_gz(
        &self,
        py: Python<'_>,
        filename: &Bound<'_, PyAny>,
        dirs: &Bound<'_, PyAny>,
    ) -> PyResult<bool> {
        let restore = || {
            self.run(
                py,
                Operation::Extract {
                    archive: filename.extract()?,
                    directory: dirs.extract()?,
                },
            )
        };
        match restore() {
            Ok(()) => Ok(true),
            Err(err) if err.is_instance_of::<pyo3::exceptions::PyException>(py) => Ok(false),
            Err(err) => Err(err),
        }
    }

    #[pyo3(signature = (old, need_backup=true))]
    fn rename(&self, py: Python<'_>, old: PathBuf, need_backup: bool) -> PyResult<()> {
        let stamp = py
            .import("datetime")?
            .getattr("datetime")?
            .call_method0("now")?
            .call_method1("strftime", ("%Y-%m-%d-%H-%M-%S",))?
            .extract()?;
        self.run(
            py,
            Operation::Rename {
                old,
                need_backup,
                stamp,
            },
        )
    }
}

fn bind(
    module: &Bound<'_, PyModule>,
    files: &Bound<'_, LocalFiles>,
    glue: &Bound<'_, PyAny>,
    names: &[&str],
) -> PyResult<()> {
    for &name in names {
        let callback = glue.call_method1("function_adapter", (files.getattr(name)?,))?;
        callback.setattr("__module__", module.name()?)?;
        callback.setattr("__name__", name)?;
        callback.setattr("__qualname__", name)?;
        module.setattr(name, callback)?;
    }
    Ok(())
}

/// Install once in build_shared, after helpers::shared and the scoped httpx alias.
pub(crate) fn install(py: Python<'_>, root: &Path, modules: &Bound<'_, PyDict>) -> PyResult<()> {
    let glue = item(modules, "pagermaid.static")?.getattr("_async")?;
    let files = Bound::new(
        py,
        LocalFiles {
            root: root.canonicalize()?,
        },
    )?;
    let backup = new_module(py, "pagermaid.modules.backup")?;
    bind(&backup, &files, &glue, &["make_tar_gz", "un_tar_gz"])?;
    backup.setattr("pgm_backup_zip_name", "pagermaid_backup.tar.gz")?;

    let update = new_module(py, "pagermaid.update")?;
    let migration = new_module(py, "pagermaid.update.v1402")?;
    let path = py.import("pathlib")?.getattr("Path")?;
    for (attr, filename) in [
        ("data", "data"),
        ("session", "pagermaid.session"),
        ("config", "config.yml"),
        ("docker", "install.lock"),
        ("log", "pagermaid.log.txt"),
    ] {
        migration.setattr(attr, path.call1((root.join(filename),))?)?;
    }
    bind(&migration, &files, &glue, &["rename"])?;
    // v1514 installed only an import alias. The scoped import resolver already
    // maps httpx and its submodules to this exact httpx2 package.
    let alias = new_module(py, "pagermaid.update.v1514")?;
    alias.setattr("httpx2", item(modules, "httpx")?)?;
    for module in [&backup, &update, &migration, &alias] {
        insert_module(modules, module)?;
    }
    Ok(())
}
