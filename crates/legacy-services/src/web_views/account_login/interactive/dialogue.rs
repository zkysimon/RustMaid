//! One cancellable user/HTTP operation at a time. Both the password POST and
//! QR GET go to the native console selected and authenticated by the operator.
use pyo3::{
    exceptions::{PyPermissionError, PyRuntimeError, PyTypeError},
    prelude::*,
    types::{PyDict, PyString},
};

use super::{private_io_failed, read, LoginSdk};

const QR: &str = "/pagermaid/api/web_login";

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Qr,
    Phone,
    Code,
    Password,
}

#[pyclass]
struct Dialogue {
    sdk: Py<LoginSdk>,
    console: Py<PyAny>,
    http: Py<PyAny>,
    origin: String,
    step: Step,
    result: Py<PyAny>,
    pending: Option<Py<PyAny>>,
    shown: Option<String>,
    hint: Option<String>,
    tried_password: bool,
}

pub(super) fn begin<'py>(
    py: Python<'py>,
    console: &Bound<'py, PyAny>,
    http: Bound<'py, PyAny>,
    origin: String,
    sdk: &Py<LoginSdk>,
    qr: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let result = py
        .import("asyncio")?
        .call_method0("get_running_loop")?
        .call_method0("create_future")?;
    let dialog = Bound::new(
        py,
        Dialogue {
            sdk: sdk.clone_ref(py),
            console: console.clone().unbind(),
            http: http.unbind(),
            origin,
            step: if qr { Step::Qr } else { Step::Phone },
            result: result.clone().unbind(),
            pending: None,
            shown: None,
            hint: None,
            tried_password: false,
        },
    )?;
    Dialogue::schedule(&dialog)?;
    let args = PyDict::new(py);
    args.set_item("cleanup", dialog.getattr("stop")?)?;
    sdk.get()
        .glue
        .bind(py)
        .call_method("then", (result,), Some(&args))
}

impl Dialogue {
    fn schedule(slf: &Bound<'_, Self>) -> PyResult<()> {
        let py = slf.py();
        let this = slf.borrow();
        let glue = this.sdk.get().glue.bind(py);
        let io = this.console.bind(py);
        let sdk = this.sdk.get();
        let pending = match this.step {
            Step::Qr => {
                let options = PyDict::new(py);
                options.set_item("follow_redirects", false)?;
                this.http.bind(py).call_method(
                    "get",
                    (format!("{}{QR}", this.origin),),
                    Some(&options),
                )?
            }
            step => {
                let input = match step {
                    Step::Phone => read(
                        glue,
                        io,
                        "Telegram phone number (including country code): ",
                        false,
                    )?,
                    Step::Code => read(glue, io, "Telegram sign-in code: ", true)?,
                    Step::Password => {
                        let configured = if !sdk.modify && !this.tried_password {
                            sdk.client.bind(py).getattr("password")?
                        } else {
                            py.None().into_bound(py)
                        };
                        if configured.is_truthy()? {
                            configured
                        } else {
                            let prompt = match &this.hint {
                                Some(hint) if !hint.is_empty() => {
                                    format!("Password hint: {hint}\nEnter password: ")
                                }
                                _ => "Enter password: ".to_owned(),
                            };
                            read(glue, io, &prompt, true)?
                        }
                    }
                    Step::Qr => unreachable!(),
                };
                glue.call_method1("then", (input, slf.getattr("submit")?))?
            }
        };
        let pending = glue.call_method1("then", (pending, slf.getattr("reply")?))?;
        let task = py
            .import("asyncio")?
            .call_method1("create_task", (pending,))?;
        task.call_method1("add_done_callback", (slf.getattr("advanced")?,))?;
        drop(this);
        slf.borrow_mut().pending = Some(task.unbind());
        Ok(())
    }
}

#[pymethods]
impl Dialogue {
    fn submit<'py>(&mut self, answer: &Bound<'py, PyString>) -> PyResult<Bound<'py, PyAny>> {
        let (path, key) = match self.step {
            Step::Phone => ("/pagermaid/api/web_login_phone", "phone"),
            Step::Code => ("/pagermaid/api/web_login_code", "code"),
            Step::Password => {
                if answer.to_str()?.is_empty() && !self.sdk.get().modify {
                    return Err(PyRuntimeError::new_err(
                        "The native console does not support password recovery. Recover the account in an official Telegram client.",
                    ));
                }
                self.tried_password = true;
                (QR, "password")
            }
            Step::Qr => return Err(PyRuntimeError::new_err("Unexpected login input")),
        };
        let py = answer.py();
        let body = PyDict::new(py);
        body.set_item(key, answer)?;
        let options = PyDict::new(py);
        options.set_item("json", body)?;
        options.set_item("follow_redirects", false)?;
        self.http
            .bind(py)
            .call_method("post", (format!("{}{path}", self.origin),), Some(&options))
    }

    fn reply<'py>(
        slf: &Bound<'py, Self>,
        response: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        match response.getattr("status_code")?.extract::<u16>()? {
            200 => (),
            400 | 401 | 403 => {
                return Err(PyPermissionError::new_err(
                    "Native login console authorization was rejected",
                ))
            }
            _ => {
                return Err(PyRuntimeError::new_err(
                    "The native console rejected the login step",
                ))
            }
        }
        let body = response.call_method0("json")?.downcast_into::<PyDict>()?;
        let status: i32 = crate::item(&body, "status")?.extract()?;
        let mut this = slf.borrow_mut();
        match status {
            0 => {
                // The SDK checks the real parent account after this receipt.
                return Ok(true.into_pyobject(py)?.to_owned().into_any());
            }
            1 => {
                let url: String = crate::item(&body, "content")?.extract()?;
                if url
                    .strip_prefix("tg://login?token=")
                    .is_none_or(str::is_empty)
                {
                    return Err(PyRuntimeError::new_err("Invalid QR login response"));
                }
                this.step = Step::Qr;
                let shown = if this.shown.as_ref() == Some(&url) {
                    py.None().into_bound(py)
                } else {
                    let show = this.console.bind(py).getattr("show_qr")?;
                    if !py
                        .import("inspect")?
                        .call_method1("iscoroutinefunction", (&show,))?
                        .is_truthy()?
                    {
                        return Err(PyTypeError::new_err(
                            "login_console.show_qr must be an async private display callback",
                        ));
                    }
                    let receipt = show.call1((&url,))?;
                    this.shown = Some(url);
                    receipt
                };
                return this.sdk.get().glue.bind(py).call_method1(
                    "then",
                    (
                        shown,
                        slf.getattr("wait_scan")?,
                        wrap_pyfunction!(private_io_failed, py)?,
                    ),
                );
            }
            2 => {
                let sdk = this.sdk.get();
                if this.tried_password && !sdk.modify {
                    sdk.client.bind(py).setattr("password", py.None())?;
                }
                this.hint = if sdk.modify {
                    None
                } else {
                    body.get_item("content")?
                        .and_then(|hint| hint.extract().ok())
                };
                this.step = Step::Password;
            }
            3 if this.step == Step::Qr
                && crate::item(&body, "msg")?.eq("登录状态过期，请重新扫码登录")? =>
            {
                // Telegram can expire a scan while the operator is choosing a device.
                this.shown = None;
                return Self::wait_scan(py.None().bind(py));
            }
            4 => this.step = Step::Code,
            _ => return Err(PyRuntimeError::new_err("Account sign-in did not complete")),
        }
        Ok(py.None().into_bound(py))
    }

    #[staticmethod]
    fn wait_scan<'py>(_unused: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        _unused.py().import("asyncio")?.call_method1("sleep", (2,))
    }

    fn advanced(slf: &Bound<'_, Self>, task: &Bound<'_, PyAny>) -> PyResult<()> {
        let py = slf.py();
        let result = slf.borrow().result.clone_ref(py);
        let next = task.call_method0("result");
        slf.borrow_mut().pending = None;
        if result.bind(py).call_method0("done")?.is_truthy()? {
            return Ok(());
        }
        let advanced = next.and_then(|finished| {
            if finished.is_truthy()? {
                result.call_method1(py, "set_result", (py.None(),))?;
                Ok(())
            } else {
                Self::schedule(slf)
            }
        });
        if let Err(error) = advanced {
            result.call_method1(py, "set_exception", (error.value(py),))?;
        }
        Ok(())
    }

    fn stop<'py>(&mut self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        if let Some(task) = self.pending.take() {
            task.call_method0(py, "cancel")?;
            let options = PyDict::new(py);
            options.set_item("return_exceptions", true)?;
            return py
                .import("asyncio")?
                .call_method("gather", (task,), Some(&options));
        }
        Ok(py.None().into_bound(py))
    }
}
