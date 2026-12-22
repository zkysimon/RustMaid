//! Passkey helpers use an independent client's SDK transport or the managed
//! account's request-scoped native console. Both reuse the caller's session.

use pyo3::{
    exceptions::{PyNotImplementedError, PyRuntimeError, PyValueError},
    prelude::*,
    types::{PyCFunction, PyDict, PyModule, PyString},
};

use crate::{export, insert_module, item, new_module};

mod assertion;
mod models;

pub(crate) const MODULE: &str = "pyromod.methods.sign_in_passkey";

fn managed<'py>(
    module: &Bound<'py, PyModule>,
    client: &Bound<'py, PyAny>,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    let sdk = module.getattr("_managed")?;
    Ok(sdk.getattr("client")?.is(client).then_some(sdk))
}

fn check_transport(client: &Bound<'_, PyAny>) -> PyResult<()> {
    let py = client.py();
    // The managed SDK view has placeholder application credentials. Only the
    // parent owns its account state and may perform a login transition.
    if !py
        .import("inspect")?
        .call_method1("getattr_static", (client, "_pagermaid_account", py.None()))?
        .is_none()
    {
        return Err(PyNotImplementedError::new_err(
            "This managed client belongs to a different worker instance",
        ));
    }
    // The pinned SDK's Session.send logs the complete TL message at DEBUG.
    let logger = py.import("pyrogram.session.session")?.getattr("log")?;
    if logger
        .call_method1("isEnabledFor", (py.import("logging")?.getattr("DEBUG")?,))?
        .is_truthy()?
    {
        return Err(PyRuntimeError::new_err(
            "Passkey login requires Pyrogram packet debug logging to be disabled",
        ));
    }
    Ok(())
}

#[pyfunction(pass_module)]
fn read_options<'py>(
    module: &Bound<'py, PyModule>,
    reply: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let data = reply.getattr("options")?.getattr("data")?;
    let options = module.py().import("json")?.call_method1("loads", (data,))?;
    module
        .getattr("PasskeyLoginOptionsModel")?
        .call_method1("model_validate", (options.get_item("publicKey")?,))
}

/// Request Telegram's passkey options on the connected client used for sign-in.
#[pyfunction(pass_module)]
fn get_passkey_options<'py>(
    module: &Bound<'py, PyModule>,
    client: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if let Some(sdk) = managed(module, client)? {
        return sdk.call_method1(
            "passkey_options",
            (module.getattr("PasskeyLoginOptionsModel")?,),
        );
    }
    check_transport(client)?;
    let py = module.py();
    let args = PyDict::new(py);
    args.set_item("api_id", client.getattr("api_id")?)?;
    args.set_item("api_hash", client.getattr("api_hash")?)?;
    let request = py.import("pyrogram.raw.functions.auth")?.call_method(
        "InitPasskeyLogin",
        (),
        Some(&args),
    )?;
    module.call_method1(
        "_then",
        (
            client.call_method1("invoke", (request,))?,
            wrap_pyfunction!(read_options, module)?,
        ),
    )
}

/// Submit the device's assertion on the connection that requested its options.
/// Data-center migration errors are returned to the caller.
#[pyfunction(pass_module)]
fn authorize_by_passkey<'py>(
    module: &Bound<'py, PyModule>,
    client: &Bound<'py, PyAny>,
    credential: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if let Some(sdk) = managed(module, client)? {
        return sdk.call_method1("finish_passkey", (credential, module.py().None(), false));
    }
    check_transport(client)?;
    let request = assertion::finish_request(credential)?;
    let complete = module.py().import("functools")?.call_method1(
        "partial",
        (wrap_pyfunction!(assertion::authorized, module)?, client),
    )?;
    let options = PyDict::new(module.py());
    // A transport timeout can arrive after Telegram consumed the challenge.
    options.set_item("retries", 1)?;
    let pending = client.call_method("invoke", (request,), Some(&options))?;
    module.call_method1("_then", (pending, complete))
}

#[pyfunction(pass_module)]
fn password_hint(
    module: &Bound<'_, PyModule>,
    required: &Bound<'_, PyAny>,
    hint: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let error = PyErr::from_value(module.call_method1("QRCodeWebNeedPWDError", (hint,))?);
    error.set_cause(module.py(), Some(PyErr::from_value(required.clone())));
    Err(error)
}

#[pyfunction]
fn rejected_password(
    client: &Bound<'_, PyAny>,
    attempted: &Bound<'_, PyAny>,
    error: &Bound<'_, PyAny>,
) -> PyResult<()> {
    if client.getattr("password")?.is(attempted) {
        client.setattr("password", client.py().None())?;
    }
    Err(PyErr::from_value(error.clone()))
}

#[pyfunction(pass_module)]
fn password_required<'py>(
    module: &Bound<'py, PyModule>,
    client: &Bound<'py, PyAny>,
    required: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    check_transport(client)?;
    let py = module.py();
    let partial = py.import("functools")?.getattr("partial")?;
    let password = client.getattr("password")?;
    if password.is_truthy()? {
        let clear = partial.call1((
            wrap_pyfunction!(rejected_password, module)?,
            client,
            &password,
        ))?;
        let errors = PyDict::new(py);
        errors.set_item(
            "exceptions",
            py.import("pyrogram.errors")?.getattr("BadRequest")?,
        )?;
        return module.call_method(
            "_then",
            (
                client.call_method1("check_password", (password,))?,
                py.None(),
                clear,
            ),
            Some(&errors),
        );
    }
    let hint = partial.call1((wrap_pyfunction!(password_hint, module)?, required))?;
    module.call_method1("_then", (client.call_method0("get_password_hint")?, hint))
}

/// Continue the same login with an assertion or an SDK two-step password check.
#[pyfunction(pass_module, signature = (client, credential=None, password=None))]
fn authorize_by_passkey_web<'py>(
    module: &Bound<'py, PyModule>,
    client: &Bound<'py, PyAny>,
    credential: Option<&Bound<'py, PyAny>>,
    password: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    if let Some(sdk) = managed(module, client)? {
        return sdk.call_method1("finish_passkey", (credential, password, true));
    }
    if let Some(password) = password {
        check_transport(client)?;
        return client.call_method1("check_password", (password,));
    }
    let credential =
        credential.ok_or_else(|| PyValueError::new_err("A passkey assertion is required"))?;
    let py = module.py();
    let fallback = py.import("functools")?.call_method1(
        "partial",
        (wrap_pyfunction!(password_required, module)?, client),
    )?;
    let options = PyDict::new(py);
    options.set_item(
        "exceptions",
        py.import("pyrogram.errors")?
            .getattr("SessionPasswordNeeded")?,
    )?;
    let handled = module.call_method(
        "_then",
        (
            module.call_method1("authorize_by_passkey", (client, credential))?,
            py.None(),
            fallback,
        ),
        Some(&options),
    )?;
    // The shared then() returns its failure callback's result directly. Await
    // the hint/password coroutine on this same task before exposing the result.
    module.call_method1("_then", (handled, module.getattr("_resolve")?))
}

// inspect.signature follows the wrapper to its native callable. Keep its public
// signature and the annotations consulted by Python frameworks in agreement.
fn coroutine<'py>(
    module: &Bound<'py, PyModule>,
    glue: &Bound<'py, PyAny>,
    function: Bound<'py, PyCFunction>,
    params: &[(&str, &Bound<'py, PyAny>)],
    returns: Option<&Bound<'py, PyAny>>,
) -> PyResult<()> {
    let py = module.py();
    let public = glue.call_method1("coroutine", (&function,))?;
    let signature = py
        .import("inspect")?
        .call_method1("signature", (&function,))?;
    let parameters = signature.getattr("parameters")?.call_method0("copy")?;
    let annotations = PyDict::new(py);
    for &(name, ty) in params {
        annotations.set_item(name, ty)?;
        let hint = PyDict::new(py);
        hint.set_item("annotation", ty)?;
        let parameter = parameters
            .get_item(name)?
            .call_method("replace", (), Some(&hint))?;
        parameters.set_item(name, parameter)?;
    }
    let options = PyDict::new(py);
    options.set_item("parameters", parameters.call_method0("values")?)?;
    if let Some(ty) = returns {
        options.set_item("return_annotation", ty)?;
        annotations.set_item("return", ty)?;
    }
    public.setattr(
        "__signature__",
        signature.call_method("replace", (), Some(&options))?,
    )?;
    public.setattr("__annotations__", annotations)?;
    module
        .dict()
        .set_item(function.getattr("__name__")?, public)
}

pub(crate) fn install<'py>(
    modules: &Bound<'py, PyDict>,
    shared: &Bound<'py, PyDict>,
    modify: bool,
) -> PyResult<()> {
    let py = modules.py();
    let module = match shared.get_item(MODULE)? {
        Some(existing) => existing.downcast_into::<PyModule>()?,
        None => {
            let module = new_module(py, MODULE)?;
            let glue = item(modules, "pagermaid.static")?.getattr("_async")?;
            module.setattr("_then", glue.getattr("then")?)?;
            module.setattr("_resolve", glue.getattr("resolve")?)?;
            export(
                &module,
                &item(shared, "_dialog_errors")?,
                &["QRCodeWebNeedPWDError"],
            )?;
            models::install(&module)?;
            let client = PyString::new(py, "Client").into_any();
            let credential = module.getattr("CredentialModel")?;
            let optional = py.import("typing")?.getattr("Optional")?;
            coroutine(
                &module,
                &glue,
                wrap_pyfunction!(get_passkey_options, &module)?,
                &[("client", &client)],
                Some(&module.getattr("PasskeyLoginOptionsModel")?),
            )?;
            coroutine(
                &module,
                &glue,
                wrap_pyfunction!(authorize_by_passkey, &module)?,
                &[("client", &client), ("credential", &credential)],
                None,
            )?;
            coroutine(
                &module,
                &glue,
                wrap_pyfunction!(authorize_by_passkey_web, &module)?,
                &[
                    ("client", &client),
                    ("credential", &optional.get_item(&credential)?),
                    ("password", &optional.get_item(py.get_type::<PyString>())?),
                ],
                None,
            )?;

            // Both Web views are shared across dialects. Preserve their original
            // imports even when a Modify plugin initializes the worker first.
            let page = item(modules, "pagermaid.web.api.web_login_passkey")?
                .downcast_into::<PyModule>()?;
            export(
                &page,
                &module,
                &[
                    "CredentialModel",
                    "get_passkey_options",
                    "authorize_by_passkey_web",
                ],
            )?;
            export(
                &page,
                &item(modules, "pagermaid.web.api.web_login")?,
                &["UserModel", "web_login"],
            )?;
            shared.set_item(MODULE, &module)?;
            module
        }
    };
    if !modify {
        for name in ["pyromod", "pyromod.methods"] {
            if !modules.contains(name)? {
                insert_module(modules, &new_module(py, name)?)?;
            }
        }
        insert_module(modules, &module)?;
    }
    Ok(())
}
