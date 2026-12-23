//! Interactive helpers borrow the installed clients. A caller can explicitly
//! bind an authenticated native-console HTTP client and async UI callbacks to
//! login_console. Worker stdio belongs to the protocol, even during startup.
use pyo3::{
    exceptions::{PyEOFError, PyPermissionError, PyRuntimeError, PyTypeError},
    prelude::*,
    types::{PyDict, PyModule, PyString},
};

use super::{annotate, publish, LoginSdk};

#[path = "interactive/dialogue.rs"]
mod dialogue;
#[path = "interactive/lifecycle.rs"]
mod lifecycle;

#[pyclass(frozen)]
struct Interactive {
    sdk: Py<LoginSdk>,
    bridge: Py<PyAny>,
    config: Py<PyAny>,
    web_origin: Option<(String, u16)>,
    console: Py<PyAny>,
    lock: Py<PyAny>,
}

impl Interactive {
    fn managed(&self, client: &Bound<'_, PyAny>) -> PyResult<()> {
        if !self.sdk.get().client.bind(client.py()).is(client) {
            return Err(PyPermissionError::new_err(
                "Login requires this instance's managed client",
            ));
        }
        Ok(())
    }

    fn io<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let console = self.console.bind(py).call_method1("get", (py.None(),))?;
        if console.is_none() {
            return Err(PyRuntimeError::new_err(
                "Interactive login requires a bound login_console with an authenticated HTTP client and async user input",
            ));
        }
        Ok(console)
    }

    fn console_origin(&self, http: &Bound<'_, PyAny>) -> PyResult<String> {
        let denied = || {
            PyPermissionError::new_err(
                "login_console.http must use this instance's native console origin",
            )
        };
        let (expected_host, expected_port) = self.web_origin.as_ref().ok_or_else(denied)?;
        let base = http.getattr("base_url")?;
        let host: String = base.getattr("host")?.extract()?;
        let scheme: String = base.getattr("scheme")?.extract()?;
        let default_port = match scheme.as_str() {
            "http" => 80,
            "https" => 443,
            _ => return Err(denied()),
        };
        let port = base
            .getattr("port")?
            .extract::<Option<u16>>()?
            .unwrap_or(default_port);
        let compatible_host = match expected_host.as_str() {
            "0.0.0.0" => host == "127.0.0.1",
            "::" => host == "::1",
            expected => host.eq_ignore_ascii_case(expected),
        };
        if !compatible_host
            || port != *expected_port
            || !base.getattr("path")?.eq("/")?
            || base.getattr("userinfo")?.is_truthy()?
            || base.getattr("query")?.is_truthy()?
            || base.getattr("fragment")?.is_truthy()?
        {
            return Err(denied());
        }
        let host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host
        };
        Ok(format!("{scheme}://{host}:{port}"))
    }
}

#[pyfunction]
fn input_text<'py>(value: &Bound<'py, PyString>) -> Bound<'py, PyString> {
    value.clone()
}

// Worker failures can be printed by the dispatcher. A private display/input
// callback can include its argument in an exception message.
#[pyfunction]
fn private_io_failed(error: &Bound<'_, PyAny>) -> PyResult<()> {
    let py = error.py();
    let safe = if error.is_instance_of::<PyEOFError>() {
        PyEOFError::new_err("Login console input was closed")
    } else {
        PyRuntimeError::new_err("Login console input or private display failed")
    };
    safe.value(py).setattr("__suppress_context__", true)?;
    Err(safe)
}

#[pyfunction]
fn store_dc_field<'py>(
    setter: &Bound<'py, PyAny>,
    value: &Bound<'py, PyAny>,
    _previous: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    setter.call1((value,))
}

#[pyfunction]
fn mirror_dc(
    session: &Bound<'_, PyAny>,
    dc: i32,
    address: &str,
    port: u16,
    _previous: &Bound<'_, PyAny>,
) -> PyResult<()> {
    session.call_method1("set_dc", (dc, address, port))?;
    Ok(())
}

fn read<'py>(
    glue: &Bound<'py, PyAny>,
    console: &Bound<'py, PyAny>,
    prompt: &str,
    hide: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let py = console.py();
    let reader = console.getattr("read")?;
    if !py
        .import("inspect")?
        .call_method1("iscoroutinefunction", (&reader,))?
        .is_truthy()?
    {
        return Err(PyTypeError::new_err(
            "login_console.read must be an async user-input callback",
        ));
    }
    let kwargs = PyDict::new(py);
    kwargs.set_item("hide", hide)?;
    let pending = reader.call((prompt,), Some(&kwargs))?;
    glue.call_method1(
        "then",
        (
            pending,
            wrap_pyfunction!(input_text, py)?,
            wrap_pyfunction!(private_io_failed, py)?,
        ),
    )
}

#[pymethods]
impl Interactive {
    fn __traverse__(&self, visit: pyo3::PyVisit<'_>) -> Result<(), pyo3::PyTraverseError> {
        visit.call(&self.sdk)?;
        visit.call(&self.bridge)?;
        visit.call(&self.config)?;
        visit.call(&self.console)?;
        visit.call(&self.lock)
    }

    /// Read from the explicitly bound login_console.read(prompt, *, hide) coroutine.
    #[pyo3(signature = (prompt="", *, hide=false, r#loop=None), text_signature = "($self, prompt='', *, hide=False, loop=None)")]
    fn ainput<'py>(
        &self,
        py: Python<'py>,
        prompt: &str,
        hide: bool,
        r#loop: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let aio = py.import("asyncio")?;
        if let Some(event_loop) = r#loop {
            if event_loop.is_instance(&aio.getattr("AbstractEventLoop")?)?
                && !event_loop.is(&aio.call_method0("get_running_loop")?)
            {
                return Err(PyRuntimeError::new_err(
                    "The input loop is not the current event loop",
                ));
            }
        }
        read(self.sdk.get().glue.bind(py), &self.io(py)?, prompt, hide)
    }

    /// Authorize the managed account. For pending login, set login_console to
    /// an object with an authenticated native-console http client, async
    /// read(prompt, *, hide), and show_qr(url) for private presentation.
    fn authorize_by_qrcode<'py>(
        slf: &Bound<'py, Self>,
        client: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        lifecycle::run(slf, client, false)
    }

    fn start_client<'py>(
        slf: &Bound<'py, Self>,
        client: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        lifecycle::run(slf, client, true)
    }

    fn migrate_to_dc<'py>(
        slf: &Bound<'py, Self>,
        client: &Bound<'py, PyAny>,
        dc_id: i32,
    ) -> PyResult<Bound<'py, PyAny>> {
        let this = slf.get();
        this.managed(client)?;
        let py = slf.py();
        if this.lock.bind(py).call_method0("locked")?.is_truthy()? {
            return Err(PyRuntimeError::new_err(
                "An account login operation is already in progress",
            ));
        }
        let invoke = py
            .import("functools")?
            .call_method1("partial", (slf.getattr("request_dc")?, dc_id))?;
        let options = PyDict::new(py);
        options.set_item("context", this.lock.bind(py))?;
        let operation = this.sdk.get().glue.bind(py).call_method(
            "then",
            (py.None(), invoke),
            Some(&options),
        )?;
        // Keep the lock until an accepted parent transition has updated both
        // client views, even when its calling plugin cancels its await.
        py.import("asyncio")?.call_method1("shield", (operation,))
    }

    fn request_dc<'py>(
        slf: &Bound<'py, Self>,
        dc_id: i32,
        _unused: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let this = slf.get();
        let py = slf.py();
        let receipt = this
            .bridge
            .bind(py)
            .getattr("wire")?
            .call_method1("migrate_to_dc", (dc_id,))?;
        let confirm = py
            .import("functools")?
            .call_method1("partial", (slf.getattr("migrated")?, dc_id))?;
        this.sdk
            .get()
            .glue
            .bind(py)
            .call_method1("then", (receipt, confirm))
    }

    fn migrated<'py>(
        &self,
        dc_id: i32,
        receipt: &Bound<'py, PyDict>,
    ) -> PyResult<Bound<'py, PyAny>> {
        if receipt
            .get_item("dc_id")?
            .and_then(|id| id.extract::<i32>().ok())
            != Some(dc_id)
        {
            return Err(PyRuntimeError::new_err(
                "The parent did not confirm login DC migration",
            ));
        }
        let py = receipt.py();
        let sdk = self.sdk.get();
        let address: String = crate::item(receipt, "server_address")?.extract()?;
        let port: u16 = crate::item(receipt, "port")?.extract()?;
        if address.parse::<std::net::IpAddr>().is_err() || port == 0 {
            return Err(PyRuntimeError::new_err(
                "Invalid login DC endpoint from parent",
            ));
        }
        let storage = sdk.client.bind(py).getattr("storage")?;
        let then = sdk.glue.bind(py).getattr("then")?;
        let partial = py.import("functools")?.getattr("partial")?;
        let setter = wrap_pyfunction!(store_dc_field, py)?;
        let mut write = storage.call_method1("server_address", (&address,))?;
        for (field, value) in [("port", i32::from(port)), ("dc_id", dc_id)] {
            write = then.call1((
                write,
                partial.call1((&setter, storage.getattr(field)?, value))?,
            ))?;
        }
        let session = self.bridge.bind(py).getattr("modify")?.getattr("session")?;
        let mirror = partial.call1((
            wrap_pyfunction!(mirror_dc, py)?,
            session,
            dc_id,
            address,
            port,
        ))?;
        then.call1((write, mirror))
    }
}

pub(super) fn install<'py>(
    module: &Bound<'py, PyModule>,
    sdk: &Bound<'py, LoginSdk>,
    bridge: &Bound<'py, PyAny>,
    config: &Bound<'py, PyAny>,
    shared: &Bound<'py, PyDict>,
    client_type: &Bound<'py, PyAny>,
) -> PyResult<()> {
    let py = module.py();
    let aio = py.import("asyncio")?;
    let key = "_interactive_login";
    let (console, lock) = match shared.get_item(key)? {
        Some(value) => value.extract()?,
        None => {
            let console = py
                .import("contextvars")?
                .call_method1("ContextVar", ("pagermaid_login_console",))?;
            let lock = aio.call_method0("Lock")?;
            shared.set_item(key, (&console, &lock))?;
            (console, lock)
        }
    };
    module.setattr("login_console", &console)?;
    let control = Bound::new(
        py,
        Interactive {
            sdk: sdk.clone().unbind(),
            bridge: bridge.clone().unbind(),
            config: config.clone().unbind(),
            web_origin: config
                .getattr("WEB_HOST")?
                .extract::<String>()
                .ok()
                .map(|host| host.trim_matches(['[', ']']).to_ascii_lowercase())
                .zip(config.getattr("WEB_PORT")?.extract::<u16>().ok()),
            console: console.unbind(),
            lock: lock.unbind(),
        },
    )?;
    let glue = sdk.get().glue.bind(py);
    for name in ["authorize_by_qrcode", "start_client"] {
        publish(module, &control, glue, name, Some(("client", client_type)))?;
    }
    if sdk.get().modify {
        let input = publish(
            module,
            &control,
            glue,
            "ainput",
            Some(("prompt", py.get_type::<PyString>().as_any())),
        )?;
        annotate(
            &input,
            Some(("hide", py.get_type::<pyo3::types::PyBool>().as_any())),
            None,
        )?;
        let ty = py
            .import("typing")?
            .getattr("Optional")?
            .get_item(aio.getattr("AbstractEventLoop")?)?;
        annotate(&input, Some(("loop", &ty)), None)?;
    } else {
        let client = PyString::new(py, "Client").into_any();
        let migrate = publish(
            module,
            &control,
            glue,
            "migrate_to_dc",
            Some(("client", &client)),
        )?;
        annotate(
            &migrate,
            Some(("dc_id", py.get_type::<pyo3::types::PyInt>().as_any())),
            None,
        )?;
    }
    Ok(())
}
