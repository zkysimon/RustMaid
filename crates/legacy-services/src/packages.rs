//! Build argument vectors for the worker interpreter; subprocesses run directly.
use crate::{function_exports, new_module};
use pyo3::{
    prelude::*,
    types::{PyDict, PyModule},
};
use std::path::PathBuf;

fn interpreter(py: Python<'_>, python: Option<Bound<'_, PyAny>>) -> PyResult<String> {
    if let Some(explicit) = python {
        return py
            .import("os")?
            .call_method1("fsdecode", (explicit,))?
            .extract();
    }
    let env = py.import("os")?.getattr("environ")?;
    if let Some(path) = env
        .call_method1("get", ("VIRTUAL_ENV",))?
        .extract::<Option<PathBuf>>()?
    {
        let interpreter = path.join(if cfg!(windows) {
            "Scripts/python.exe"
        } else {
            "bin/python"
        });
        if interpreter.is_file() {
            return py
                .import("os")?
                .call_method1("fsdecode", (interpreter,))?
                .extract();
        }
    }
    py.import("sys")?.getattr("executable")?.extract()
}

#[pyfunction(signature=(args,python=None),text_signature="(args, python=sys.executable)")]
fn package_install_command(
    py: Python<'_>,
    args: &Bound<'_, PyAny>,
    python: Option<Bound<'_, PyAny>>,
) -> PyResult<Vec<String>> {
    let python = interpreter(py, python)?;
    // uv has its own install scheme and does not use pip's configured target.
    let pip_target = py
        .import("os")?
        .getattr("environ")?
        .call_method1("get", ("PIP_TARGET",))?
        .is_truthy()?;
    let prefer_uv = !pip_target
        && !py
            .import("shutil")?
            .call_method1("which", ("uv",))?
            .is_none();
    let mut command = if prefer_uv {
        vec![
            "uv".into(),
            "pip".into(),
            "install".into(),
            "--python".into(),
            python,
        ]
    } else {
        vec![python, "-m".into(), "pip".into(), "install".into()]
    };
    for arg in args.try_iter()? {
        command.push(arg?.extract()?);
    }
    Ok(command)
}
#[pyfunction(signature=(args,python=None),text_signature="(args, python=sys.executable)")]
fn package_install_shell_command<'py>(
    py: Python<'py>,
    args: &Bound<'py, PyAny>,
    python: Option<Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    py.import("shlex")?
        .call_method1("join", (package_install_command(py, args, python)?,))
}
#[pyfunction(signature=(args,python=None),text_signature="(args, python=sys.executable)")]
pub(crate) fn install_package(
    py: Python<'_>,
    args: &Bound<'_, PyAny>,
    python: Option<Bound<'_, PyAny>>,
) -> PyResult<i32> {
    let command = package_install_command(py, args, python)?;
    let kwargs = PyDict::new(py);
    kwargs.set_item("shell", false)?;
    py.import("subprocess")?
        .call_method("run", (command,), Some(&kwargs))?
        .getattr("returncode")?
        .extract()
}
pub(crate) fn module<'py>(
    py: Python<'py>,
    glue: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyModule>> {
    let module = new_module(py, "pagermaid.utils._package")?;
    for f in [
        wrap_pyfunction!(package_install_command, &module)?,
        wrap_pyfunction!(package_install_shell_command, &module)?,
        wrap_pyfunction!(install_package, &module)?,
    ] {
        module.add_function(f)?;
    }
    function_exports(
        &module,
        glue,
        &[
            "package_install_command",
            "package_install_shell_command",
            "install_package",
        ],
    )?;
    Ok(module)
}
