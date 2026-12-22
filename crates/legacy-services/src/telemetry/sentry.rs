//! Use a private Sentry client so importing a plugin cannot install global
//! hooks, attach HTTP requests, capture locals, or change another SDK client.
use pyo3::{
    exceptions::{PyAttributeError, PyBaseException, PyException, PyImportError},
    prelude::*,
    types::{PyDict, PyList, PyModule, PyTuple},
};

use super::{command_name, enabled, register, sender, with_me};
use crate::{export, function_exports, helpers::asynchronous, item, messaging::optional};

const SESSION_ERRORS: [&str; 6] = [
    "AuthKeyInvalid",
    "AuthKeyUnregistered",
    "SessionExpired",
    "SessionRevoked",
    "UserDeactivated",
    "UserDeactivatedBan",
];

pub(super) fn sdk_exports(
    module: &Bound<'_, PyModule>,
    modules: &Bound<'_, PyDict>,
    modify: bool,
) -> PyResult<()> {
    let py = module.py();
    let pyro = py.import("pyrogram.errors")?;
    let telethon = py.import("telethon.errors")?;
    export(module, &pyro, &["Unauthorized", "UsernameInvalid"])?;
    if modify {
        export(
            module,
            &telethon,
            &["UnauthorizedError", "UsernameInvalidError"],
        )?;
    }
    let mut session_errors = Vec::new();
    for name in SESSION_ERRORS {
        session_errors.push(pyro.getattr(name)?);
        session_errors.push(telethon.getattr(format!("{name}Error"))?);
    }
    module.setattr("_session_errors", PyTuple::new(py, session_errors)?)?;
    export(
        module,
        &item(modules, "pagermaid.utils")?,
        &["SessionFileManager"],
    )?;
    export(
        module,
        &item(modules, "pagermaid.version")?,
        &["pgm_version"],
    )?;
    module.add_function(wrap_pyfunction!(optional_export, module)?)
}

#[pyfunction(pass_module, name = "__getattr__")]
fn optional_export<'py>(module: &Bound<'py, PyModule>, name: &str) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    if !name.starts_with("__") {
        if let Some(source) = module.dict().get_item("_delegate")? {
            return source.getattr(name);
        }
    }
    let value = match name {
        "sentry_sdk" => py.import("sentry_sdk").map(Bound::into_any),
        "HttpxIntegration" => py
            .import("sentry_sdk.integrations.httpx")
            .and_then(|m| m.getattr(name)),
        _ => return Err(PyAttributeError::new_err(name.to_owned())),
    };
    value.map_err(|err| {
        if err.is_instance_of::<PyImportError>(py) {
            PyAttributeError::new_err(format!("{name} requires the optional Sentry SDK"))
        } else {
            err
        }
    })
}

fn client<'py>(module: &Bound<'py, PyModule>) -> PyResult<Option<Bound<'py, PyAny>>> {
    if !enabled(module, "ERROR_REPORT", "SENTRY_API")? {
        return Ok(None);
    }
    if let Some(existing) = module.dict().get_item("_client")? {
        return Ok((!existing.is_none()).then_some(existing));
    }
    let Some(sdk) = optional(module, "sentry_sdk")? else {
        module.setattr("_client", module.py().None())?;
        return Ok(None);
    };
    let options = PyDict::new(module.py());
    options.set_item("dsn", module.getattr("_credential")?)?;
    options.set_item("release", module.getattr("sentry_sdk_git_hash")?)?;
    options.set_item("environment", "production")?;
    options.set_item("before_send", module.getattr("sentry_before_send")?)?;
    for option in [
        "default_integrations",
        "auto_session_tracking",
        "send_default_pii",
        "send_client_reports",
    ] {
        options.set_item(option, false)?;
    }
    match sdk.call_method("Client", (), Some(&options)) {
        Ok(client) => {
            module.setattr("_client", &client)?;
            Ok(Some(client))
        }
        Err(err) if err.is_instance_of::<PyException>(module.py()) => {
            // A malformed DSN or an incompatible optional SDK must not break
            // a worker's startup. Exception strings can contain the full DSN.
            module.setattr("_client", module.py().None())?;
            module
                .py()
                .import("logging")?
                .call_method1("getLogger", ("pagermaid",))?
                .call_method1(
                    "warning",
                    ("Could not initialize the configured Sentry client",),
                )?;
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

fn exception<'py>(info: &Bound<'py, PyAny>) -> PyResult<Option<Bound<'py, PyAny>>> {
    let value = if let Ok(info) = info.downcast::<PyTuple>() {
        if info.len() < 2 {
            return Ok(None);
        }
        info.get_item(1)?
    } else {
        info.clone()
    };
    Ok(value.is_instance_of::<PyBaseException>().then_some(value))
}

fn peer_id(peer: &Bound<'_, PyAny>) -> Option<String> {
    let number = peer
        .extract::<i64>()
        .ok()
        .or_else(|| peer.extract::<&str>().ok()?.parse::<i64>().ok())?;
    Some(number.to_string())
}

fn dict_field<'py>(dict: &Bound<'py, PyDict>, name: &str) -> PyResult<Option<Bound<'py, PyDict>>> {
    Ok(dict
        .get_item(name)?
        .and_then(|x| x.downcast_into::<PyDict>().ok()))
}

// before_send also runs after the SDK has added machine metadata. Rebuild the
// envelope from the supported fields; request bodies, message text, exception
// values, stack frames, breadcrumbs and local variables have no place in it.
fn event_metadata<'py>(
    module: &Bound<'py, PyModule>,
    event: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyDict>> {
    let py = module.py();
    let clean = PyDict::new(py);
    if let Some(id) = event
        .get_item("event_id")?
        .and_then(|x| x.extract::<String>().ok())
        .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        clean.set_item("event_id", id)?;
    }
    clean.set_item("level", "error")?;
    clean.set_item("platform", "python")?;
    clean.set_item("release", module.getattr("sentry_sdk_git_hash")?)?;
    clean.set_item("environment", "production")?;
    if let Some(error) = dict_field(event, "exception")? {
        let types = PyList::empty(py);
        if let Some(values) = error
            .get_item("values")?
            .and_then(|v| v.downcast_into::<PyList>().ok())
        {
            for value in values {
                if let Ok(entry) = value.downcast::<PyDict>() {
                    if let Some(name) = entry.get_item("type")?.and_then(|t| command_name(&t)) {
                        let detail = PyDict::new(py);
                        detail.set_item("type", name)?;
                        types.append(detail)?;
                    }
                }
            }
        }
        let error = PyDict::new(py);
        error.set_item("values", types)?;
        clean.set_item("exception", error)?;
    }
    if let Some(user) = dict_field(event, "user")? {
        if let Some(id) = user.get_item("id")?.and_then(|v| peer_id(&v)) {
            let user = PyDict::new(py);
            user.set_item("id", id)?;
            clean.set_item("user", user)?;
        }
    }
    if let Some(tags) = dict_field(event, "tags")? {
        if let Some(name) = tags.get_item("com")?.and_then(|v| command_name(&v)) {
            let tags = PyDict::new(py);
            tags.set_item("com", name)?;
            clean.set_item("tags", tags)?;
        }
    }
    if let Some(contexts) = dict_field(event, "contexts")? {
        if let Some(target) = dict_field(&contexts, "Target")? {
            let ids = PyDict::new(py);
            for key in ["ChatID", "UserID"] {
                if let Some(id) = target.get_item(key)?.and_then(|v| peer_id(&v)) {
                    ids.set_item(key, id)?;
                }
            }
            let contexts = PyDict::new(py);
            contexts.set_item("Target", ids)?;
            clean.set_item("contexts", contexts)?;
        }
    }
    Ok(clean)
}

#[pyfunction(pass_module)]
fn sentry_before_send<'py>(
    module: &Bound<'py, PyModule>,
    event: &Bound<'py, PyDict>,
    hint: &Bound<'py, PyDict>,
) -> PyResult<Option<Bound<'py, PyDict>>> {
    if !enabled(module, "ERROR_REPORT", "SENTRY_API")? {
        return Ok(None);
    }
    if let Some(info) = hint.get_item("exc_info")? {
        if let Some(exc) = exception(&info)? {
            if exc.is_instance(&module.getattr("_session_errors")?)? {
                // Only the parent owns account logout, session files and exit.
                return Ok(None);
            }
        }
    }
    if let Some(attachments) = hint.get_item("attachments")? {
        if attachments.is_truthy()? {
            return Ok(None);
        }
    }
    let now: f64 = module.call_method0("time")?.extract()?;
    let previous: f64 = module.getattr("sentry_sdk_report_time")?.extract()?;
    module.setattr("sentry_sdk_report_time", now)?;
    if now > previous + 30.0 {
        Ok(Some(event_metadata(module, event)?))
    } else {
        Ok(None)
    }
}

#[pyfunction(pass_module)]
fn identify(module: &Bound<'_, PyModule>, me: &Bound<'_, PyAny>) -> PyResult<()> {
    module.setattr("_user_id", peer_id(&me.getattr("id")?))
}

#[pyfunction(pass_module)]
fn sentry_init_id<'py>(
    module: &Bound<'py, PyModule>,
    bot: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if client(module)?.is_none() {
        return Ok(module.py().None().into_bound(module.py()));
    }
    with_me(module, bot, wrap_pyfunction!(identify, module)?.as_any())
}

#[pyfunction(pass_module, signature=(message, command, exc_info, **kwargs), text_signature="($module, message, command, exc_info, **_)")]
fn sentry_report(
    module: &Bound<'_, PyModule>,
    message: &Bound<'_, PyAny>,
    command: &Bound<'_, PyAny>,
    exc_info: &Bound<'_, PyAny>,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<()> {
    let _ = kwargs;
    let py = module.py();
    let Some(client) = client(module)? else {
        return Ok(());
    };
    let info = if exc_info.is_none() {
        py.import("sys")?.call_method0("exc_info")?
    } else {
        exc_info.clone()
    };
    let Some(exc) = exception(&info)? else {
        return Ok(());
    };
    if exc.is_instance(&module.getattr("_session_errors")?)? {
        return Ok(());
    }
    let event = PyDict::new(py);
    let detail = PyDict::new(py);
    detail.set_item("type", exc.get_type().getattr("__name__")?)?;
    let error = PyDict::new(py);
    error.set_item("values", PyList::new(py, [detail])?)?;
    event.set_item("exception", error)?;
    if let Some(id) = optional(module, "_user_id")? {
        let user = PyDict::new(py);
        user.set_item("id", id)?;
        event.set_item("user", user)?;
    }
    let chat = if message.hasattr("chat_id")? {
        message.getattr("chat_id")?
    } else {
        message.getattr("chat")?.getattr("id")?
    };
    let target = PyDict::new(py);
    target.set_item("ChatID", peer_id(&chat))?;
    target.set_item("UserID", peer_id(&sender(message)?))?;
    let contexts = PyDict::new(py);
    contexts.set_item("Target", target)?;
    event.set_item("contexts", contexts)?;
    if let Some(name) = command_name(command) {
        let tags = PyDict::new(py);
        tags.set_item("com", name)?;
        event.set_item("tags", tags)?;
    }
    // Pass neither the exception object nor its traceback to the SDK.
    client.call_method1("capture_event", (event,))?;
    Ok(())
}

#[pyfunction(pass_module, name = "_close_sentry")]
fn close_sentry<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let Some(client) = module.dict().get_item("_client")?.filter(|c| !c.is_none()) else {
        return Ok(py.None().into_bound(py));
    };
    module.delattr("_client")?;
    // Closing the private transport may wait for its queue.
    py.import("asyncio")?
        .call_method1("to_thread", (client.getattr("close")?, 2.0))
}

pub(super) fn install(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    module.setattr("time", py.import("time")?.getattr("time")?)?;
    module.setattr("sentry_sdk_report_time", module.call_method0("time")?)?;
    module.setattr("sentry_sdk_git_hash", module.getattr("pgm_version")?)?;
    module.add_function(wrap_pyfunction!(sentry_before_send, module)?)?;
    function_exports(module, &module.getattr("_async")?, &["sentry_before_send"])?;
    module.add_function(wrap_pyfunction!(sentry_init_id, module)?)?;
    module.add_function(wrap_pyfunction!(sentry_report, module)?)?;
    asynchronous(module, "sentry_init_id")?;
    asynchronous(module, "sentry_report")?;
    if enabled(module, "ERROR_REPORT", "SENTRY_API")? {
        module.add_function(wrap_pyfunction!(close_sentry, module)?)?;
        asynchronous(module, "_close_sentry")?;
        register(module, "on_shutdown", "_close_sentry")?;
        register(module, "on_startup", "sentry_init_id")?;
        register(module, "process_error", "sentry_report")?;
    }
    Ok(())
}

pub(super) fn share(module: &Bound<'_, PyModule>, source: &Bound<'_, PyAny>) -> PyResult<()> {
    module.setattr("_delegate", source)?;
    export(
        module,
        source,
        &[
            "sentry_before_send",
            "sentry_init_id",
            "sentry_report",
            "time",
            "sentry_sdk_git_hash",
        ],
    )
}
