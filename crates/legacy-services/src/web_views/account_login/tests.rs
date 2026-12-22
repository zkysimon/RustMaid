use crate::{item, service_modules};
use pyo3::{prelude::*, types::PyDict};
use std::ffi::CString;

#[test]
#[ignore = "requires the pinned SDKs and FastAPI"]
fn account_handlers_and_qr_sdks_use_the_scoped_native_view() {
    crate::run_embedded_test(|py| {
        exercise(
            py,
            include_str!("../../../tests/fixtures/web_account_login.py"),
        )
    });
}

#[test]
#[ignore = "requires the pinned SDKs and Starlette"]
fn managed_passkey_helpers_use_the_matching_native_request() {
    crate::run_embedded_test(|py| {
        exercise(
            py,
            include_str!("../../../tests/fixtures/managed_passkey.py"),
        )
    });
}

fn exercise(py: Python<'_>, fixture: &str) -> PyResult<()> {
    let root = tempfile::tempdir()?;
    let shared = PyDict::new(py);
    let bridge = py.import("unittest.mock")?.call_method0("Mock")?;
    let asyncio = py.import("asyncio")?;
    let event_loop = asyncio.call_method0("new_event_loop")?;
    asyncio.call_method1("set_event_loop", (&event_loop,))?;
    let scope = PyDict::new(py);
    scope.set_item("bridge", &bridge)?;
    scope.set_item("loop", &event_loop)?;
    for dialect in ["modify", "pyro"] {
        scope.set_item(
            dialect,
            service_modules(py, root.path(), &bridge, dialect, &shared)?,
        )?;
    }
    let source = CString::new(fixture).unwrap();
    let result = py.run(&source, Some(&scope), None);
    event_loop.call_method1(
        "run_until_complete",
        (item(&shared, "client")?.call_method0("aclose")?,),
    )?;
    item(&shared, "sqlite")?.call_method0("close")?;
    event_loop.call_method0("close")?;
    asyncio.call_method1("set_event_loop", (py.None(),))?;
    result.inspect_err(|e| e.print(py))
}
