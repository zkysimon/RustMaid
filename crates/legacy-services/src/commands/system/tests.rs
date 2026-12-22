use super::*;
use std::path::PathBuf;

#[pyfunction]
fn views<'py>(
    py: Python<'py>,
    root: PathBuf,
    bridge: &Bound<'py, PyAny>,
    dialect: &str,
    shared: &Bound<'py, PyDict>,
) -> PyResult<Py<PyDict>> {
    crate::service_modules(py, &root, bridge, dialect, shared)
}

#[test]
fn restart_helpers_preserve_signatures_owner_and_pending_edits_in_both_sdks() {
    crate::run_embedded_test(|py| {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join("data"))?;
        std::fs::write(
            dir.path().join("data/config.yml"),
            "application_language: en\n",
        )?;
        let fixture = PyModule::new(py, "restart_fixture")?;
        fixture.setattr("root", dir.path())?;
        fixture.add_function(wrap_pyfunction!(views, &fixture)?)?;
        py.run(
            pyo3::ffi::c_str!(include_str!("../../../tests/fixtures/system.py")),
            Some(&fixture.dict()),
            None,
        )
        .inspect_err(|e| e.print(py))
    })
}
