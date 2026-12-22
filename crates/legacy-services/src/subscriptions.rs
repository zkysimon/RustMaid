use crate::{
    class, new_module,
    sdk_types::{constructor, method},
};
use pyo3::{
    prelude::*,
    types::{PyDict, PyList, PyModule},
};

#[pyfunction(text_signature = "(self, name)")]
fn initialize(instance: &Bound<'_, PyAny>, name: &str) -> PyResult<()> {
    instance.setattr("name", name)
}

fn key(instance: &Bound<'_, PyAny>) -> PyResult<String> {
    Ok(format!("{}.sub", instance.getattr("name")?.str()?))
}

#[pyfunction(text_signature = "(self)")]
fn get_subs<'py>(instance: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    instance
        .getattr("_sqlite")?
        .call_method1("get", (key(instance)?, PyList::empty(instance.py())))
}

fn locked<T>(instance: &Bound<'_, PyAny>, operation: impl FnOnce() -> PyResult<T>) -> PyResult<T> {
    // SqliteDict releases the GIL while waiting for its worker.
    let lock = instance.getattr("_lock")?;
    lock.call_method0("acquire")?;
    let result = operation();
    lock.call_method0("release")?;
    result
}

fn change(instance: &Bound<'_, PyAny>, uid: &Bound<'_, PyAny>, add: bool) -> PyResult<bool> {
    locked(instance, || {
        let values = get_subs(instance)?;
        if values.contains(uid)? == add {
            return Ok(false);
        }
        values.call_method1(if add { "append" } else { "remove" }, (uid,))?;
        instance
            .getattr("_sqlite")?
            .set_item(key(instance)?, values)?;
        Ok(true)
    })
}
#[pyfunction(text_signature = "(self, uid)")]
fn add_id(instance: &Bound<'_, PyAny>, uid: &Bound<'_, PyAny>) -> PyResult<bool> {
    change(instance, uid, true)
}
#[pyfunction(text_signature = "(self, uid)")]
fn del_id(instance: &Bound<'_, PyAny>, uid: &Bound<'_, PyAny>) -> PyResult<bool> {
    change(instance, uid, false)
}
#[pyfunction(text_signature = "(self, uid)")]
fn check_id(instance: &Bound<'_, PyAny>, uid: &Bound<'_, PyAny>) -> PyResult<bool> {
    get_subs(instance)?.contains(uid)
}
#[pyfunction(text_signature = "(self)")]
fn clear_subs(instance: &Bound<'_, PyAny>) -> PyResult<()> {
    locked(instance, || {
        instance
            .getattr("_sqlite")?
            .call_method1("pop", (key(instance)?, instance.py().None()))?;
        Ok(())
    })
}
pub(crate) fn module<'py>(
    py: Python<'py>,
    glue: &Bound<'py, PyAny>,
    db: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyModule>> {
    let module = new_module(py, "pagermaid.utils._sub")?;
    let attrs = PyDict::new(py);
    attrs.set_item("__module__", "pagermaid.utils._sub")?;
    attrs.set_item("_sqlite", db)?;
    attrs.set_item("_lock", py.import("threading")?.call_method0("RLock")?)?;
    attrs.set_item(
        "__init__",
        constructor(glue, &wrap_pyfunction!(initialize, py)?)?,
    )?;
    for (name, f) in [
        ("get_subs", wrap_pyfunction!(get_subs, py)?),
        ("clear_subs", wrap_pyfunction!(clear_subs, py)?),
        ("add_id", wrap_pyfunction!(add_id, py)?),
        ("del_id", wrap_pyfunction!(del_id, py)?),
        ("check_id", wrap_pyfunction!(check_id, py)?),
    ] {
        attrs.set_item(name, method(glue, &f, false)?)?;
    }
    module.setattr(
        "Sub",
        class(
            py,
            "Sub",
            &py.import("builtins")?.getattr("object")?,
            &attrs,
        )?,
    )?;
    Ok(module)
}
