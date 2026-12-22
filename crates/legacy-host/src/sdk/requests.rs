//! Preserve the SDK's request validation and its per-item batch results.
use pyo3::{
    exceptions::{PyBaseException, PyTypeError},
    prelude::*,
    types::PyList,
};

#[pyfunction]
pub(super) fn _resolve_request<'py>(
    client: &Bound<'py, PyAny>,
    request: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = client.py();
    if !request.is_instance(&py.import("telethon.tl")?.getattr("TLRequest")?)? {
        return Err(PyTypeError::new_err("Expected a Telethon TLRequest"));
    }
    request.call_method1("resolve", (client, py.import("telethon.utils")?))
}

#[pyfunction]
pub(super) fn _batch_result<'py>(
    requests: &Bound<'py, PyList>,
    results: &Bound<'py, PyList>,
) -> PyResult<Bound<'py, PyList>> {
    if results
        .iter()
        .any(|item| item.is_instance_of::<PyBaseException>())
    {
        let py = results.py();
        let errors = PyList::empty(py);
        let values = PyList::empty(py);
        for item in results.iter() {
            if item.is_instance_of::<PyBaseException>() {
                errors.append(item)?;
                values.append(py.None())?;
            } else {
                errors.append(py.None())?;
                values.append(item)?;
            }
        }
        let error = py
            .import("telethon.errors")?
            .call_method1("MultiError", (errors, values, requests))?;
        return Err(PyErr::from_value(error));
    }
    Ok(results.clone())
}
