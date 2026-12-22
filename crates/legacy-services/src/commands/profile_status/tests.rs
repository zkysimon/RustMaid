use super::*;
use pyo3::types::PyModule;
use std::path::Path;

#[pyfunction]
fn query_fixture(py: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
    super::status::read_wmic(py, Path::new("fixture/WMIC.exe"), "wmic os get Caption")
}

#[test]
fn plugin_helpers_use_synthetic_system_sources_and_telethon_replies() {
    crate::run_embedded_test(|py| {
        let root = tempfile::tempdir()?;
        let shared = PyDict::new(py);
        let bridge = py.import("unittest.mock")?.call_method0("Mock")?;
        let scope = PyModule::new(py, "profile_status_tests")?;
        let asyncio = py.import("asyncio")?;
        let event_loop = asyncio.call_method0("new_event_loop")?;
        asyncio.call_method1("set_event_loop", (&event_loop,))?;
        let result = (|| {
            for dialect in ["pyro", "modify"] {
                let modules = crate::service_modules(py, root.path(), &bridge, dialect, &shared)?
                    .into_bound(py);
                scope.setattr(dialect, modules)?;
            }
            scope.add_function(wrap_pyfunction!(query_fixture, &scope)?)?;
            scope.setattr("loop", &event_loop)?;
            py.run(
                pyo3::ffi::c_str!(include_str!("../../../tests/fixtures/profile_status.py")),
                Some(&scope.dict()),
                None,
            )
        })();
        asyncio.call_method1("set_event_loop", (py.None(),))?;
        event_loop.call_method0("close")?;
        result.inspect_err(|err| err.print(py))
    });
}
