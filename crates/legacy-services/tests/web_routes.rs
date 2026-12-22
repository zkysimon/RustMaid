use std::sync::Mutex;

use pagermaid_legacy_services::{service_modules, WebChange};
use pyo3::{prelude::*, types::PyDict};

// The fixture replaces only the transport. Consume the request with the same
// Rust check as the worker, then let the test observe the submitted fields.
#[pyfunction]
fn unpack_change<'py>(
    wire: &Bound<'py, PyAny>,
    change: &mut WebChange,
) -> PyResult<(String, Bound<'py, PyAny>, Bound<'py, PyDict>)> {
    change.take(wire)
}

#[test]
fn basic_plugins_need_neither_optional_web_package() -> PyResult<()> {
    exercise(false)
}

#[test]
#[ignore = "requires the optional FastAPI and AMIS packages"]
fn mounted_web_routes_and_amis_exports() -> PyResult<()> {
    exercise(true)
}

fn exercise(with_web: bool) -> PyResult<()> {
    // The tests run in the same embedded interpreter, including the temporary
    // sys.modules entries that simulate a worker without the Web packages.
    static INTERPRETER: Mutex<()> = Mutex::new(());
    let _lock = INTERPRETER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Python::with_gil(|py| {
        let root = tempfile::tempdir()?;
        let shared = PyDict::new(py);
        let bridge = py.import("unittest.mock")?.call_method0("Mock")?;
        let asyncio = py.import("asyncio")?;
        let event_loop = asyncio.call_method0("new_event_loop")?;
        asyncio.call_method1("set_event_loop", (&event_loop,))?;
        let imports = py
            .import("sys")?
            .getattr("modules")?
            .downcast_into::<PyDict>()?;
        let mut saved = Vec::new();
        if !with_web {
            for name in ["amis", "fastapi"] {
                saved.push((name, imports.get_item(name)?));
                imports.set_item(name, py.None())?;
            }
        }
        let result = (|| -> PyResult<()> {
            let scope = PyDict::new(py);
            for dialect in ["pyro", "modify"] {
                let modules =
                    service_modules(py, root.path(), &bridge, dialect, &shared)?.into_bound(py);
                scope.set_item(dialect, modules.get_item("pagermaid.web")?.unwrap())?;
                scope.set_item(format!("{dialect}_views"), modules)?;
            }
            scope.set_item("wire", bridge.getattr("wire")?)?;
            scope.set_item("unpack_change", wrap_pyfunction!(unpack_change, py)?)?;
            scope.set_item("loop", &event_loop)?;
            let script = if with_web {
                pyo3::ffi::c_str!(include_str!("fixtures/web_routes.py"))
            } else {
                pyo3::ffi::c_str!(
                    r#"
from inspect import iscoroutinefunction, signature
for web, modules in ((pyro, pyro_views), (modify, modify_views)):
    for name in ("bot_restart", "bot_update"):
        fn = getattr(modules["pagermaid.web.api.bot_info"], name)
        assert iscoroutinefunction(fn) and str(signature(fn)) == "()"
    fn = modules["pagermaid.web.api.plugin"].set_remote_plugin_status
    assert iscoroutinefunction(fn) and str(signature(fn)) == "(data: dict)"
    assert web.Config is modules["pagermaid.config"].Config
    assert web.pages.main is modules["pagermaid.web.pages.main"]
    assert web.api.login.UserModel().password is None
    for read, missing in ((lambda: web.Web, "fastapi"), (lambda: web.api.help_route, "fastapi"),
                          (lambda: web.pages.admin_app, "amis")):
        try:
            read()
        except ModuleNotFoundError as exc:
            assert exc.name == missing
        else:
            raise AssertionError(missing)
"#
                )
            };
            py.run(script, Some(&scope), None)
        })();
        for (name, value) in saved {
            match value {
                Some(value) => imports.set_item(name, value)?,
                None => imports.del_item(name)?,
            }
        }
        if let Some(client) = shared.get_item("client")? {
            event_loop.call_method1("run_until_complete", (client.call_method0("aclose")?,))?;
        }
        if let Some(db) = shared.get_item("sqlite")? {
            db.call_method0("close")?;
        }
        event_loop.call_method0("close")?;
        asyncio.call_method1("set_event_loop", (py.None(),))?;
        result
    })
}
