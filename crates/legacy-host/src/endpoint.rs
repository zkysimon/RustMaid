use pyo3::prelude::*;
use pyo3::types::PyDict;

use crate::protocol::Wire;

/// Replaces the SDK's socket-owning session or sender, including per-DC media endpoints.
#[pyclass]
pub struct Endpoint {
    #[pyo3(get)]
    wire: Py<Wire>,
    #[pyo3(get)]
    dc_id: Option<i32>,
}

impl Endpoint {
    pub fn new(wire: Py<Wire>, dc_id: Option<i32>) -> Self {
        Self { wire, dc_id }
    }
}

#[pymethods]
impl Endpoint {
    #[pyo3(signature=(query, **_options))]
    fn invoke(
        &self,
        py: Python<'_>,
        query: Py<PyAny>,
        _options: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Py<PyAny>> {
        self.wire.borrow_mut(py).raw(py, "pyro", query, self.dc_id)
    }

    #[pyo3(signature=(request, ordered=false))]
    fn send(&self, py: Python<'_>, request: Py<PyAny>, ordered: bool) -> PyResult<Py<PyAny>> {
        // The caller has already awaited preceding items in an ordered batch.
        let _ = ordered;
        self.wire
            .borrow_mut(py)
            .raw(py, "modify", request, self.dc_id)
    }

    fn stop(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let future = py
            .import("asyncio")?
            .call_method0("get_running_loop")?
            .call_method0("create_future")?;
        future.call_method1("set_result", (py.None(),))?;
        Ok(future.unbind())
    }
}
