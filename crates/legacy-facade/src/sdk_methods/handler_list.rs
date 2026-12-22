//! The v1 Modify constructor uses a list so the SDK can remove and iterate its
//! builders normally, while append orders equal-priority callbacks stably.
use super::adapter;
use pyo3::{
    prelude::*,
    types::{PyDict, PyList, PyModule, PyTuple},
};

const MODULE: &str = "pyromod.utils.handler_priority";

#[pyfunction(name = "_priority", text_signature = "(self, entry)")]
fn priority<'py>(
    entries: &Bound<'py, PyAny>,
    entry: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = entries.py();
    let pair = py.get_type::<PyTuple>().call1((entry,))?;
    let (_, callback): (Bound<'_, PyAny>, Bound<'_, PyAny>) = pair.extract()?;
    py.import("builtins")?.call_method1(
        "getattr",
        (
            callback,
            entries.getattr("PRIORITY_KEY")?,
            entries.getattr("DEFAULT_PRIORITY")?,
        ),
    )
}

#[pyfunction(signature = (entries, _HandlerList__object), text_signature = "(self, _HandlerList__object)")]
#[allow(non_snake_case)]
fn append(entries: &Bound<'_, PyAny>, _HandlerList__object: &Bound<'_, PyAny>) -> PyResult<()> {
    let py = entries.py();
    let key = entries.getattr("_priority")?;
    let options = PyDict::new(py);
    options.set_item("key", &key)?;
    let value = key.call1((_HandlerList__object,))?;
    let index =
        py.import("bisect")?
            .call_method("bisect_right", (entries, value), Some(&options))?;
    entries.call_method1("insert", (index, _HandlerList__object))?;
    Ok(())
}

pub(super) fn module<'py>(sdk: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyModule>> {
    let py = sdk.py();
    let module = PyModule::new(py, MODULE)?;
    module.setattr("__package__", "pyromod.utils")?;
    let attrs = PyDict::new(py);
    attrs.set_item("__module__", MODULE)?;
    attrs.set_item(
        "__doc__",
        "Telethon event registrations ordered by priority, then by insertion order.",
    )?;
    attrs.set_item("PRIORITY_KEY", "_priority")?;
    attrs.set_item("DEFAULT_PRIORITY", 50)?;
    for function in [
        wrap_pyfunction!(priority, &module)?,
        wrap_pyfunction!(append, &module)?,
    ] {
        let name = function.getattr("__name__")?;
        let method = adapter(sdk, function.as_any(), false)?;
        method.setattr("__qualname__", format!("HandlerList.{name}"))?;
        attrs.set_item(name, method)?;
    }
    let class = py.import("builtins")?.getattr("type")?.call1((
        "HandlerList",
        (py.get_type::<PyList>(),),
        attrs,
    ))?;
    module.setattr("HandlerList", class)?;
    Ok(module)
}
