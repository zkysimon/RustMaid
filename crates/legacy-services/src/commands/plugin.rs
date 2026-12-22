//! The async command views share the parent's registered apt implementations.
use super::{optional_attr, sdk_arguments, view, Arguments, Export, Message};
use crate::{function_exports, item};
use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyDict, PyModule},
};
use std::path::{Component, Path, PathBuf};

const fn child(name: &'static str, method: &'static str) -> Export {
    Export::command(name, method, Message, Message)
        .args(Arguments::AptChild)
        .child()
}
pub(super) const EXPORTS: &[Export] = &[
    Export::command("plugin", "apt", Message, Message).args(Arguments::Fixed("")),
    child("plugin_install", "apt.install"),
    child("plugin_remove", "apt.remove"),
    child("plugin_status", "apt.status"),
    child("plugin_enable", "apt.enable"),
    child("plugin_disable", "apt.disable"),
    child("plugin_upload", "apt.upload"),
    child("plugin_update", "apt.update"),
    child("plugin_search", "apt.search"),
    child("plugin_show", "apt.show"),
    child("plugin_list", "apt.list"),
    child("plugin_export", "apt.export"),
    Export::command("apt_source", "apt_source", Message, Message).args(Arguments::Parameters),
];

#[pyfunction]
pub(super) fn refresh_local(
    manager: &Bound<'_, PyAny>,
    _receipt: &Bound<'_, PyAny>,
) -> PyResult<()> {
    manager.call_method0("load_local_plugins")?;
    Ok(())
}

pub(super) fn parameters(message: &Bound<'_, PyAny>) -> PyResult<Vec<String>> {
    if let Some(parts) = optional_attr(message, "parameter")? {
        return parts.extract();
    }
    Ok(sdk_arguments(message, false)?
        .split_whitespace()
        .map(str::to_owned)
        .collect())
}

// A live callback needs the parent's authority even for a synchronous helper.
// Only the normalized selection travels over the wire. The parent opens the file.
#[pyfunction(pass_module)]
fn move_plugin(module: &Bound<'_, PyModule>, file_path: PathBuf) -> PyResult<()> {
    if file_path.components().any(|c| c == Component::ParentDir) {
        return Err(PyValueError::new_err(
            "expected an instance plugin attachment",
        ));
    }
    let root: PathBuf = module.getattr("_instance_root")?.extract()?;
    let name = file_path
        .file_name()
        .ok_or_else(|| PyValueError::new_err("missing plugin filename"))?;
    let parent = file_path.parent().unwrap_or_else(|| Path::new(""));
    let parent = if file_path.is_absolute() {
        parent.canonicalize()?
    } else {
        root.join(parent)
    };
    let relative = if parent == root {
        PathBuf::from(name)
    } else if parent == root.join("downloads") {
        Path::new("downloads").join(name)
    } else {
        return Err(PyValueError::new_err(
            "select a plugin in the instance root or downloads directory",
        ));
    };
    let selection = relative
        .to_str()
        .ok_or_else(|| PyValueError::new_err("expected a UTF-8 filename"))?
        .replace(std::path::MAIN_SEPARATOR, "/");
    module
        .getattr("_bridge")?
        .getattr("wire")?
        .call_method1("plugin_file", ("move", selection))?;
    module
        .getattr("plugin_manager")?
        .call_method0("load_local_plugins")?;
    Ok(())
}

#[pyfunction(pass_module)]
fn remove_plugin(module: &Bound<'_, PyModule>, name: &str) -> PyResult<()> {
    module
        .getattr("_bridge")?
        .getattr("wire")?
        .call_method1("plugin_file", ("remove", name))?;
    module
        .getattr("plugin_manager")?
        .call_method0("load_local_plugins")?;
    Ok(())
}

pub(super) fn install_helpers(
    py: Python<'_>,
    modules: &Bound<'_, PyDict>,
    glue: &Bound<'_, PyAny>,
    modify: bool,
) -> PyResult<()> {
    let module = view(py, modules, "plugin")?;
    module.setattr("_bridge", item(modules, "pagermaid")?.getattr("_bridge")?)?;
    let common = item(modules, "pagermaid.common.plugin")?;
    let plugins: PathBuf = common.getattr("plugins_path")?.extract()?;
    module.setattr(
        "_instance_root",
        plugins.parent().expect("instance plugin directory"),
    )?;
    for name in ["plugin_manager", "plugin_remote_manager", "PluginRemote"] {
        module.setattr(name, common.getattr(name)?)?;
    }
    if !modify {
        module.setattr(
            "LinkPreviewOptions",
            py.import("pyrogram.types")?.getattr("LinkPreviewOptions")?,
        )?;
    }
    module.add_function(wrap_pyfunction!(move_plugin, &module)?)?;
    module.add_function(wrap_pyfunction!(remove_plugin, &module)?)?;
    function_exports(&module, glue, &["move_plugin", "remove_plugin"])
}
