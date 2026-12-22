//! The two SDKs expose one release updater. The parent authenticates the original
//! dispatch and owns release selection, installation, chat edits and restart.
use super::{completed, optional_attr, view, views};
use crate::{annotate, export, helpers::asynchronous, insert_module, item, new_module};
use pyo3::{
    exceptions::PyTypeError,
    prelude::*,
    types::{PyBool, PyDict, PyModule},
};

fn discard_receipt<'py>(
    module: &Bound<'py, PyModule>,
    pending: Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if !module
        .py()
        .import("inspect")?
        .call_method1("isawaitable", (&pending,))?
        .is_truthy()?
    {
        return Err(PyTypeError::new_err(format!(
            "object {} can't be used in 'await' expression",
            pending.get_type().name()?
        )));
    }
    module
        .getattr("_async")?
        .call_method1("then", (pending, wrap_pyfunction!(completed, module)?))
}

#[pyfunction(pass_module, signature=(force=false))]
fn update<'py>(
    module: &Bound<'py, PyModule>,
    #[pyo3(from_py_with = PyAnyMethods::is_truthy)] force: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let params = PyDict::new(module.py());
    params.set_item("force", force)?;
    let pending = module
        .getattr("_bridge")?
        .getattr("wire")?
        .call_method1("framework", ("command", "update", params))?;
    discard_receipt(module, pending)
}

#[pyfunction(name = "update", pass_module)]
fn command<'py>(
    module: &Bound<'py, PyModule>,
    message: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    // The historical callback used len(message.parameter), including for
    // arbitrary nonempty argument lists. Only this flag crosses the wire.
    let force = message.getattr("parameter")?.len()? > 0;
    discard_receipt(module, module.call_method1("update_function", (force,))?)
}

pub(super) fn install<'py>(
    py: Python<'py>,
    modules: &Bound<'py, PyDict>,
    bridge: &Bound<'py, PyAny>,
    glue: &Bound<'py, PyAny>,
    scope: &Bound<'py, PyDict>,
) -> PyResult<()> {
    let shared = item(modules, "pagermaid.static")?;
    let common = match optional_attr(&shared, "_update_module")? {
        Some(existing) => existing.downcast_into::<PyModule>()?,
        None => {
            let module = new_module(py, "pagermaid.common.update")?;
            module.setattr("_bridge", bridge)?;
            module.setattr("_async", glue)?;
            module.add_function(wrap_pyfunction!(update, &module)?)?;
            asynchronous(&module, "update")?;
            annotate(
                &module.getattr("update")?,
                Some(("force", py.get_type::<PyBool>().as_any())),
                None,
            )?;
            shared.setattr("_update_module", &module)?;
            module
        }
    };
    insert_module(modules, &common)?;

    let commands = view(py, modules, "update")?;
    commands.setattr("_async", glue)?;
    commands.setattr("update_function", common.getattr("update")?)?;
    export(&commands, &item(modules, "pagermaid.enums")?, &["Message"])?;
    let callback = glue.call_method1("coroutine", (wrap_pyfunction!(command, &commands)?,))?;
    annotate(
        &callback,
        Some(("message", &commands.getattr("Message")?)),
        None,
    )?;
    let callbacks = PyDict::new(py);
    callbacks.set_item("update", (callback, "update"))?;
    views::install(&commands, scope, &callbacks)
}
