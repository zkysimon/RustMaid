//! Start the existing SDK view only after the parent verifies the session.
use pyo3::{exceptions::PyRuntimeError, prelude::*, types::PyDict};

use super::{dialogue, Interactive, LoginSdk};

pub(super) fn run<'py>(
    slf: &Bound<'py, Interactive>,
    client: &Bound<'py, PyAny>,
    start: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let py = slf.py();
    let control = slf.get();
    control.managed(client)?;
    let run = Bound::new(
        py,
        Run {
            control: slf.clone().unbind(),
            start,
            disconnect_on_error: false,
        },
    )?;
    let options = PyDict::new(py);
    options.set_item("context", control.lock.bind(py))?;
    options.set_item("cleanup", run.getattr("cleanup")?)?;
    control.sdk.get().glue.bind(py).call_method(
        "then",
        (py.None(), run.getattr("connect")?),
        Some(&options),
    )
}

#[pyclass]
struct Run {
    control: Py<Interactive>,
    start: bool,
    disconnect_on_error: bool,
}

impl Run {
    fn sdk(&self) -> &LoginSdk {
        self.control.get().sdk.get()
    }

    fn then<'py>(
        slf: &Bound<'py, Self>,
        pending: Bound<'py, PyAny>,
        next: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        slf.borrow()
            .sdk()
            .glue
            .bind(slf.py())
            .call_method1("then", (pending, slf.getattr(next)?))
    }
}

#[pymethods]
impl Run {
    fn connect<'py>(
        slf: &Bound<'py, Self>,
        _unused: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let this = slf.borrow();
        let client = this.sdk().client.bind(py);
        if this.sdk().modify {
            if client.call_method0("is_connected")?.is_truthy()? {
                drop(this);
                return Self::check_modify(slf, py.None().bind(py));
            }
            return Self::then(slf, client.call_method0("connect")?, "check_modify");
        }
        Self::then(slf, client.call_method0("connect")?, "connected")
    }

    fn check_modify<'py>(
        slf: &Bound<'py, Self>,
        _unused: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let pending = slf
            .borrow()
            .sdk()
            .client
            .bind(slf.py())
            .call_method0("is_user_authorized")?;
        Self::then(slf, pending, "connected")
    }

    fn connected<'py>(slf: &Bound<'py, Self>, authorized: bool) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let start = slf.borrow().start;
        slf.borrow_mut().disconnect_on_error = start;
        if authorized {
            return Self::confirmed(slf, true);
        }
        let this = slf.borrow();
        let control = this.control.get();
        let console = control.io(py)?;
        let qr = !start
            || control
                .config
                .bind(py)
                .getattr("QRCODE_LOGIN")?
                .is_truthy()?;
        let http = console.getattr("http")?;
        let origin = control.console_origin(&http)?;
        let pending = dialogue::begin(py, &console, http, origin, &control.sdk, qr)?;
        Self::then(slf, pending, "verify")
    }

    fn verify<'py>(
        slf: &Bound<'py, Self>,
        _unused: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let this = slf.borrow();
        let sdk = this.sdk();
        let method = if sdk.modify {
            "is_user_authorized"
        } else {
            "connect"
        };
        Self::then(
            slf,
            sdk.client.bind(slf.py()).call_method0(method)?,
            "confirmed",
        )
    }

    fn confirmed<'py>(slf: &Bound<'py, Self>, authorized: bool) -> PyResult<Bound<'py, PyAny>> {
        if !authorized {
            return Err(PyRuntimeError::new_err(
                "The parent has not authorized this account",
            ));
        }
        let py = slf.py();
        let this = slf.borrow();
        let sdk = this.sdk();
        let client = sdk.client.bind(py);
        if !this.start {
            return sdk.glue.bind(py).call_method1(
                "then",
                (
                    client.call_method0("get_me")?,
                    this.control.get().sdk.bind(py).getattr("require_user")?,
                ),
            );
        }
        if sdk.modify {
            return Self::then(slf, client.call_method0("start")?, "started");
        }
        Self::then(
            slf,
            client.getattr("storage")?.call_method0("is_bot")?,
            "takeout",
        )
    }

    fn takeout<'py>(
        slf: &Bound<'py, Self>,
        is_bot: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        if is_bot.is_truthy()?
            || !slf
                .borrow()
                .sdk()
                .client
                .bind(slf.py())
                .getattr("takeout")?
                .is_truthy()?
        {
            return Self::get_state(slf, is_bot);
        }
        if is_bot.is_none() {
            // A resumed parent account can precede the worker's first update.
            // Fetch identity instead of treating a missing bot flag as false.
            let client = slf.borrow().sdk().client.clone_ref(slf.py());
            return Self::then(
                slf,
                client.bind(slf.py()).call_method0("get_me")?,
                "takeout_identity",
            );
        }
        let py = slf.py();
        let request = py
            .import("pyrogram.raw.functions.account")?
            .call_method0("InitTakeoutSession")?;
        let pending = slf
            .borrow()
            .sdk()
            .client
            .bind(py)
            .call_method1("invoke", (request,))?;
        Self::then(slf, pending, "takeout_started")
    }

    fn takeout_identity<'py>(
        slf: &Bound<'py, Self>,
        user: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let user = slf.borrow().sdk().require_user(user)?;
        let bot = user
            .getattr("is_bot")?
            .is_truthy()?
            .into_pyobject(slf.py())?
            .to_owned()
            .into_any();
        Self::takeout(slf, &bot)
    }

    fn takeout_started<'py>(
        slf: &Bound<'py, Self>,
        result: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        slf.borrow()
            .sdk()
            .client
            .bind(slf.py())
            .setattr("takeout_id", result.getattr("id")?)?;
        Self::get_state(slf, result)
    }

    fn get_state<'py>(
        slf: &Bound<'py, Self>,
        _unused: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let request = py
            .import("pyrogram.raw.functions.updates")?
            .call_method0("GetState")?;
        let pending = slf
            .borrow()
            .sdk()
            .client
            .bind(py)
            .call_method1("invoke", (request,))?;
        Self::then(slf, pending, "identity")
    }

    fn identity<'py>(
        slf: &Bound<'py, Self>,
        _state: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        // In Pyro v1.5.14 the disconnect-on-failure block ends after
        // updates.GetState. Fetching me and initializing run in its else branch.
        slf.borrow_mut().disconnect_on_error = false;
        let pending = slf
            .borrow()
            .sdk()
            .client
            .bind(slf.py())
            .call_method0("get_me")?;
        Self::then(slf, pending, "initialize")
    }

    fn initialize<'py>(
        slf: &Bound<'py, Self>,
        user: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let this = slf.borrow();
        let client = this.sdk().client.bind(slf.py());
        client.setattr("me", this.sdk().require_user(user)?)?;
        if !client.getattr("is_initialized")?.is_truthy()? {
            return Self::then(slf, client.call_method0("initialize")?, "started");
        }
        drop(this);
        Self::started(slf, user)
    }

    fn started<'py>(
        slf: &Bound<'py, Self>,
        _result: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let mut this = slf.borrow_mut();
        this.disconnect_on_error = false;
        Ok(if this.sdk().modify {
            slf.py().None().into_bound(slf.py())
        } else {
            this.sdk().client.bind(slf.py()).clone()
        })
    }

    fn cleanup<'py>(&mut self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        if self.disconnect_on_error {
            return self.sdk().client.bind(py).call_method0("disconnect");
        }
        Ok(py.None().into_bound(py))
    }
}
