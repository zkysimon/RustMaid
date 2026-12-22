//! Offline file discovery and conversion for plugins. The managed SDK clients use memory
//! sessions. The Rust account process owns authorization and session migration.
mod convert;

use std::path::PathBuf;

use crate::{class, new_module, sdk_types::method};
use convert::layout;
use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyBytes, PyDict, PyModule},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Pyro,
    Modify,
}

#[pyfunction(pass_module)]
fn get_session_file_path_pyrogram<'py>(
    module: &Bound<'py, PyModule>,
) -> PyResult<Bound<'py, PyAny>> {
    let manager = module.getattr("SessionFileManager")?;
    let generic = manager.getattr("SESSION_PATH")?;
    if manager.getattr("_in_memory")?.is_truthy()? {
        return Ok(generic);
    }
    let selected = manager.getattr("REAL_SESSION_PATH")?;
    if !selected.is_none() {
        return Ok(selected);
    }
    if module
        .getattr("Config")?
        .getattr("STRING_SESSION")?
        .is_truthy()?
    {
        return Ok(generic);
    }
    let preferred = manager.getattr("SESSION_PYROGRAM_PATH")?;
    let unified = preferred.call_method1("with_name", ("pagermaid_unified.session",))?;
    for candidate in [unified, preferred, generic.clone()] {
        if layout(&candidate.extract::<PathBuf>()?) == Some(Layout::Pyro) {
            manager.setattr("REAL_SESSION_PATH", &candidate)?;
            return Ok(candidate);
        }
    }
    Ok(generic)
}
#[pyfunction(pass_module)]
fn get_session_file_path<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    module
        .getattr("SessionFileManager")?
        .call_method0("get_session_file_path_pyrogram")
}
#[pyfunction(pass_module)]
fn get_session_file_stem<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    module
        .getattr("SessionFileManager")?
        .call_method0("get_session_file_path")?
        .getattr("stem")
}
#[pyfunction(pass_module)]
fn get_session_file_path_telethon<'py>(
    module: &Bound<'py, PyModule>,
) -> PyResult<Bound<'py, PyAny>> {
    let manager = module.getattr("SessionFileManager")?;
    for name in ["SESSION_TELETHON_PATH", "SESSION_PATH"] {
        let path = manager.getattr(name)?;
        if layout(&path.extract::<PathBuf>()?) == Some(Layout::Modify) {
            return Ok(path);
        }
    }
    Err(PyValueError::new_err("No local Telethon session file"))
}
#[pyfunction(pass_module)]
fn safe_remove_session(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let manager = module.getattr("SessionFileManager")?;
    let selected = manager.getattr("REAL_SESSION_PATH")?;
    if !selected.is_none() && !manager.getattr("_in_memory")?.is_truthy()? {
        module.call_method1("safe_remove", (selected,))?;
        manager.setattr("REAL_SESSION_PATH", module.py().None())?;
    }
    Ok(())
}

fn default_address(dc: i64, test: bool) -> Option<&'static str> {
    Some(match (test, dc) {
        (true, 1) => "149.154.175.10",
        (true, 2) => "149.154.167.40",
        (true, 3) => "149.154.175.117",
        (false, 1) => "149.154.175.53",
        (false, 2) => "149.154.167.51",
        (false, 3) => "149.154.175.100",
        (false, 4) => "149.154.167.91",
        (false, 5) => "91.108.56.130",
        (false, 121) => "95.213.217.195",
        (false, 203) => "91.105.192.100",
        _ => return None,
    })
}

#[pyfunction(text_signature = "(self)")]
fn server_address<'py>(instance: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let existing = instance.getattr("server_address_str")?;
    if existing.is_truthy()? {
        return Ok(existing);
    }
    let dc: i64 = instance.getattr("dc_id")?.extract()?;
    let test = instance.getattr("test_mode")?.is_truthy()?;
    let ip = default_address(dc, test).ok_or_else(|| pyo3::exceptions::PyKeyError::new_err(dc))?;
    instance
        .py()
        .import("ipaddress")?
        .call_method1("ip_address", (ip,))
}

pub(crate) fn module<'py>(
    py: Python<'py>,
    data: &Bound<'py, PyAny>,
    config: &Bound<'py, PyAny>,
    remove: &Bound<'py, PyAny>,
    glue: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyModule>> {
    let module = new_module(py, "pagermaid.utils._session_manager")?;
    module.setattr("safe_remove", remove)?;
    module.setattr("Config", config)?;
    let attrs = PyDict::new(py);
    attrs.set_item("__module__", module.name()?)?;
    for (attr, file) in [
        ("SESSION_PATH", "pagermaid.session"),
        ("SESSION_PYROGRAM_PATH", "pagermaid_pyrogram.session"),
        ("SESSION_TELETHON_PATH", "pagermaid_telethon.session"),
    ] {
        attrs.set_item(attr, data.call_method1("joinpath", (file,))?)?;
    }
    attrs.set_item("REAL_SESSION_PATH", py.None())?;
    attrs.set_item("_in_memory", true)?;
    let builtins = py.import("builtins")?;
    for func in [
        wrap_pyfunction!(get_session_file_path, &module)?,
        wrap_pyfunction!(get_session_file_path_pyrogram, &module)?,
        wrap_pyfunction!(get_session_file_path_telethon, &module)?,
        wrap_pyfunction!(get_session_file_stem, &module)?,
        wrap_pyfunction!(safe_remove_session, &module)?,
    ] {
        let name = func.getattr("__name__")?;
        let api = glue.call_method1("function_adapter", (func,))?;
        attrs.set_item(name, builtins.call_method1("staticmethod", (api,))?)?;
    }
    module.setattr(
        "SessionFileManager",
        class(
            py,
            "SessionFileManager",
            &builtins.getattr("object")?,
            &attrs,
        )?,
    )?;
    let pydantic = py.import("pydantic")?;
    let fields = PyDict::new(py);
    fields.set_item("__module__", module.name()?)?;
    let options = PyDict::new(py);
    options.set_item("hide_input_in_errors", true)?;
    fields.set_item("__config__", options)?;
    let int = builtins.getattr("int")?;
    let flag = builtins.getattr("bool")?;
    fields.set_item("dc_id", (&int, 0))?;
    fields.set_item("api_id", (&int, 0))?;
    fields.set_item("test_mode", (&flag, false))?;
    let key = PyDict::new(py);
    key.set_item("default", PyBytes::new(py, &[]))?;
    key.set_item("repr", false)?;
    fields.set_item(
        "auth_key",
        (
            builtins.getattr("bytes")?,
            pydantic.getattr("Field")?.call((), Some(&key))?,
        ),
    )?;
    fields.set_item("date", (&int, 0))?;
    fields.set_item("user_id", (&int, 0))?;
    fields.set_item("is_bot", (&flag, false))?;
    fields.set_item("server_address_str", (builtins.getattr("str")?, ""))?;
    fields.set_item("port", (&int, 443))?;
    let model = pydantic
        .getattr("create_model")?
        .call(("TDSession",), Some(&fields))?;
    model.setattr(
        "server_address",
        builtins.call_method1(
            "property",
            (method(glue, &wrap_pyfunction!(server_address, py)?, false)?,),
        )?,
    )?;
    module.setattr("TDSession", model)?;
    convert::install(&module, glue)?;
    Ok(module)
}
