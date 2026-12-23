//! Sign-in on the current worker's managed SDK clients.
//! Only the parent can issue a challenge, require 2FA or confirm an identity.
use pyo3::{
    exceptions::{PyPermissionError, PyRuntimeError},
    prelude::*,
    types::{PyDict, PyModule, PyString},
};

use super::{publish, AccountViews, PASSKEY_2FA, QR};
use crate::{annotate, export, insert_module, item, new_module};

#[path = "interactive.rs"]
mod interactive;

const MODULE: &str = "pyromod.methods.sign_in_qrcode";

#[pyclass(frozen)]
struct LoginSdk {
    #[pyo3(get)]
    client: Py<PyAny>,
    views: Py<AccountViews>,
    glue: Py<PyAny>,
    errors: Py<PyAny>,
    modify: bool,
}

impl LoginSdk {
    fn poll<'py>(
        slf: &Bound<'py, Self>,
        client: &Bound<'py, PyAny>,
        password: Option<&Bound<'py, PyAny>>,
        web: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let sdk = slf.get();
        if !client.is(sdk.client.bind(py)) {
            return Err(PyPermissionError::new_err(
                "QR login requires this instance's managed client",
            ));
        }
        let views = sdk.views.get();
        let pending = match password {
            Some(password) => {
                views.password(py, "web_login_password", QR, || Ok(password.clone()))?
            }
            None => views.web_login_qrcode(py)?,
        };
        let parse = py
            .import("functools")?
            .call_method1("partial", (slf.getattr("result")?, web, password.is_some()))?;
        sdk.glue.bind(py).call_method1("then", (pending, parse))
    }

    fn sdk_error(&self, py: Python<'_>, pyro: &str, modify: &str) -> PyResult<PyErr> {
        let exception = if self.modify {
            py.import("telethon.errors")?
                .call_method1(modify, (py.None(),))?
        } else {
            py.import("pyrogram.errors")?.call_method0(pyro)?
        };
        Ok(PyErr::from_value(exception))
    }
}

#[pymethods]
impl LoginSdk {
    fn __traverse__(&self, visit: pyo3::PyVisit<'_>) -> Result<(), pyo3::PyTraverseError> {
        visit.call(&self.client)?;
        visit.call(&self.views)?;
        visit.call(&self.glue)?;
        visit.call(&self.errors)
    }

    fn passkey_options<'py>(
        slf: &Bound<'py, Self>,
        model: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let sdk = slf.get();
        let pending = sdk.views.get().get_passkey_parameters(py)?;
        let parse = py
            .import("functools")?
            .call_method1("partial", (slf.getattr("passkey_challenge")?, model))?;
        sdk.glue.bind(py).call_method1("then", (pending, parse))
    }

    fn passkey_challenge<'py>(
        slf: &Bound<'py, Self>,
        model: &Bound<'py, PyAny>,
        reply: &Bound<'py, PyDict>,
    ) -> PyResult<Bound<'py, PyAny>> {
        match item(reply, "status")?.extract::<i32>()? {
            1 if item(reply, "msg")?.eq("Success")? => {
                model.call_method1("model_validate", (item(reply, "content")?,))
            }
            2 | 3 => Self::passkey_result(slf, false, false, reply),
            _ => Err(PyRuntimeError::new_err(
                "The account has no pending passkey challenge",
            )),
        }
    }

    fn finish_passkey<'py>(
        slf: &Bound<'py, Self>,
        credential: &Bound<'py, PyAny>,
        password: &Bound<'py, PyAny>,
        web: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let sdk = slf.get();
        let views = sdk.views.get();
        let retry = !password.is_none();
        // Finishing an assertion and supplying a password have separate HTTP
        // paths. A request for one operation never acquires the other's scope.
        let pending = if retry {
            views.password(py, "verify_2fa", PASSKEY_2FA, || Ok(password.clone()))?
        } else {
            views.verify_passkey(credential)?
        };
        let parse = py
            .import("functools")?
            .call_method1("partial", (slf.getattr("passkey_result")?, web, retry))?;
        sdk.glue.bind(py).call_method1("then", (pending, parse))
    }

    fn passkey_result<'py>(
        slf: &Bound<'py, Self>,
        web: bool,
        retry: bool,
        reply: &Bound<'py, PyDict>,
    ) -> PyResult<Bound<'py, PyAny>> {
        match item(reply, "status")?.extract::<i32>()? {
            0 | 2 => Self::result(slf, web, retry, reply),
            3 if item(reply, "msg")?.eq("通行密钥登录已过期，请重新获取登录参数")? => {
                Err(slf
                    .get()
                    .sdk_error(slf.py(), "AuthTokenExpired", "AuthTokenExpiredError")?)
            }
            _ => Err(PyRuntimeError::new_err("Passkey sign-in did not complete")),
        }
    }

    fn sign_in_qrcode<'py>(
        slf: &Bound<'py, Self>,
        client: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        Self::poll(slf, client, None, false)
    }

    #[pyo3(signature = (client, password=None))]
    fn authorize_by_qrcode_web<'py>(
        slf: &Bound<'py, Self>,
        client: &Bound<'py, PyAny>,
        password: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        Self::poll(slf, client, password, true)
    }

    fn result<'py>(
        slf: &Bound<'py, Self>,
        web: bool,
        retry: bool,
        reply: &Bound<'py, PyDict>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let sdk = slf.get();
        let errors = sdk.errors.bind(py);
        let msg = item(reply, "msg")?;
        match item(reply, "status")?.extract::<i32>()? {
            0 if msg.eq("已登录")? || msg.eq("登录成功")? => {
                // Fetch the pinned SDK's actual user only after the native account
                // confirmed authorization. No user object is assembled from a claim.
                sdk.glue.bind(py).call_method1(
                    "then",
                    (
                        sdk.client.bind(py).call_method0("get_me")?,
                        slf.getattr("require_user")?,
                    ),
                )
            }
            1 => {
                let token = item(reply, "content")?.downcast_into::<PyString>()?;
                if token
                    .to_str()?
                    .strip_prefix("tg://login?token=")
                    .is_none_or(str::is_empty)
                {
                    return Err(PyRuntimeError::new_err("Invalid QR login response"));
                }
                if web {
                    Err(PyErr::from_value(
                        errors.call_method1("QRCodeWebCodeError", (token,))?,
                    ))
                } else {
                    Ok(token.into_any())
                }
            }
            2 if retry && msg.eq("密码错误")? => {
                Err(sdk.sdk_error(py, "PasswordHashInvalid", "PasswordHashInvalidError")?)
            }
            2 if web => {
                // Modify's pinned Web helper has no password hint.
                let hint = if sdk.modify {
                    PyString::new(py, "").into_any()
                } else {
                    item(reply, "content")?
                };
                let error =
                    PyErr::from_value(errors.call_method1("QRCodeWebNeedPWDError", (hint,))?);
                error.set_cause(
                    py,
                    Some(sdk.sdk_error(
                        py,
                        "SessionPasswordNeeded",
                        "SessionPasswordNeededError",
                    )?),
                );
                Err(error)
            }
            2 => Err(sdk.sdk_error(py, "SessionPasswordNeeded", "SessionPasswordNeededError")?),
            3 if msg.eq("登录状态过期，请重新扫码登录")? => {
                Err(sdk.sdk_error(py, "AuthTokenExpired", "AuthTokenExpiredError")?)
            }
            _ => Err(PyRuntimeError::new_err("Account sign-in did not complete")),
        }
    }

    fn require_user<'py>(&self, user: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        let sdk = if self.modify {
            "telethon.types"
        } else {
            "pyrogram.types"
        };
        if !user.is_instance(&user.py().import(sdk)?.getattr("User")?)? {
            return Err(PyRuntimeError::new_err(
                "The managed client has no authorized user",
            ));
        }
        Ok(user.clone())
    }
}

fn module<'py>(
    shared: &Bound<'py, PyDict>,
    bridge: &Bound<'py, PyAny>,
    glue: &Bound<'py, PyAny>,
    views: &Bound<'py, AccountViews>,
    config: &Bound<'py, PyAny>,
    modify: bool,
) -> PyResult<Bound<'py, PyModule>> {
    let py = shared.py();
    let dialect = if modify { "modify" } else { "pyro" };
    let key = format!("{dialect}.{MODULE}");
    if let Some(existing) = shared.get_item(&key)? {
        return Ok(existing.downcast_into()?);
    }
    let module = new_module(py, MODULE)?;
    let errors = item(shared, "_dialog_errors")?;
    export(
        &module,
        &errors,
        &["QRCodeWebCodeError", "QRCodeWebNeedPWDError"],
    )?;
    let sdk = Bound::new(
        py,
        LoginSdk {
            client: bridge.getattr(dialect)?.unbind(),
            views: views.clone().unbind(),
            glue: glue.clone().unbind(),
            errors: errors.unbind(),
            modify,
        },
    )?;
    if !modify {
        item(shared, crate::sign_in::MODULE)?.setattr("_managed", &sdk)?;
    }
    let client_type = if modify {
        PyString::new(py, "TelegramClient").into_any()
    } else {
        py.import("pyrogram")?.getattr("Client")?
    };
    let optional_str = py
        .import("typing")?
        .getattr("Optional")?
        .get_item(py.get_type::<PyString>())?;
    let client = Some(("client", &client_type));
    let sign_in = publish(&module, &sdk, glue, "sign_in_qrcode", client)?;
    annotate(&sign_in, None, Some(&optional_str))?;
    let web = publish(&module, &sdk, glue, "authorize_by_qrcode_web", client)?;
    annotate(&web, Some(("password", &optional_str)), None)?;
    interactive::install(&module, &sdk, bridge, config, shared, &client_type)?;
    shared.set_item(key, &module)?;
    Ok(module)
}

pub(super) fn install<'py>(
    modules: &Bound<'py, PyDict>,
    shared: &Bound<'py, PyDict>,
    bridge: &Bound<'py, PyAny>,
    glue: &Bound<'py, PyAny>,
    views: &Bound<'py, AccountViews>,
    login: &Bound<'py, PyModule>,
    modify: bool,
) -> PyResult<()> {
    // The shared merged Web module historically imports the Pyro helper,
    // including when the first caller happens to be a Modify plugin.
    let config = item(modules, "pagermaid.config")?.getattr("Config")?;
    let pyro = module(shared, bridge, glue, views, &config, false)?;
    if !login.dict().contains("authorize_by_qrcode_web")? {
        export(
            login,
            &pyro,
            &[
                "authorize_by_qrcode_web",
                "QRCodeWebCodeError",
                "QRCodeWebNeedPWDError",
            ],
        )?;
    }
    let sdk = if modify {
        module(shared, bridge, glue, views, &config, true)?
    } else {
        pyro
    };
    for name in ["pyromod", "pyromod.methods"] {
        if !modules.contains(name)? {
            insert_module(modules, &new_module(modules.py(), name)?)?;
        }
    }
    insert_module(modules, &sdk)
}
