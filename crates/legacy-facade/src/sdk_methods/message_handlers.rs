//! Pyromod's public handler subclasses and the shared wait claim protocol.
//! The SDK calls check and callback separately; the host observes a packet once.
use super::{adapter, Extensions};
use pyo3::{
    prelude::*,
    types::{PyDict, PyModule, PyTuple},
};

fn chat_id<'py>(message: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    Ok(message
        .getattr("chat")?
        .getattr_opt("id")?
        .unwrap_or_else(|| message.py().None().into_bound(message.py())))
}

fn current<'py>(
    client: &Bound<'py, PyAny>,
    chat: &Bound<'py, PyAny>,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    let Some(waits) = client.getattr_opt("listening")? else {
        return Ok(None);
    };
    Ok(Some(waits.call_method1("get", (chat,))?).filter(|wait| !wait.is_none()))
}

fn listener_candidate<'py>(
    client: &Bound<'py, PyAny>,
    message: &Bound<'py, PyAny>,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    let Some(wait) = current(client, &chat_id(message)?)? else {
        return Ok(None);
    };
    if wait.get_item("future")?.call_method0("done")?.is_truthy()?
        || wait.call_method1("get", ("claimed",))?.is_truthy()?
    {
        return Ok(None);
    }
    if message.getattr("outgoing")?.is_truthy()?
        && !message
            .getattr_opt("edit_date")?
            .map(|v| v.is_truthy())
            .transpose()?
            .unwrap_or(false)
        && (wait.call_method1("get", ("sending",))?.is_truthy()?
            || wait
                .call_method1("get", ("request_id",))?
                .eq(message.getattr("id")?)?)
    {
        return Ok(None);
    }
    Ok(Some(wait))
}

fn listener_lock<'py>(wait: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let lock = wait.call_method1("get", ("lock",))?;
    if !lock.is_none() {
        return Ok(lock);
    }
    // Plugins can supply an ordinary legacy listener dictionary.
    let lock = wait.py().import("asyncio")?.getattr("Lock")?.call0()?;
    wait.set_item("lock", &lock)?;
    Ok(lock)
}

fn claim_listener(
    handler: &Bound<'_, PyAny>,
    client: &Bound<'_, PyAny>,
    message: &Bound<'_, PyAny>,
    wait: &Bound<'_, PyAny>,
) -> PyResult<bool> {
    // The filter can yield, cancel its wait, and register another for the same chat.
    let chat = chat_id(message)?;
    let future = wait.get_item("future")?;
    if !current(client, &chat)?.is_some_and(|active| active.is(wait))
        || future.call_method0("done")?.is_truthy()?
    {
        return Ok(false);
    }
    if handler.is_none() {
        future.call_method1("set_result", (message,))?;
        client.call_method1("clear_listener", (chat, future))?;
    } else {
        message.setattr("_pyromod_claim", (handler, future))?;
        wait.set_item("claimed", true)?;
    }
    Ok(true)
}

fn resolve_claim(
    handler: &Bound<'_, PyAny>,
    client: &Bound<'_, PyAny>,
    message: &Bound<'_, PyAny>,
) -> PyResult<Option<bool>> {
    let Some(claim) = message
        .getattr_opt("_pyromod_claim")?
        .filter(|value| !value.is_none())
    else {
        return Ok(None);
    };
    if !claim.get_item(0)?.is(handler) {
        return Ok(None);
    }
    message.delattr("_pyromod_claim")?;
    let future = claim.get_item(1)?;
    let chat = chat_id(message)?;
    if let Some(wait) = current(client, &chat)? {
        if wait.get_item("future")?.is(&future) && !future.call_method0("done")?.is_truthy()? {
            future.call_method1("set_result", (message,))?;
            client.call_method1("clear_listener", (chat, future))?;
            return Ok(Some(true));
        }
    }
    Ok(Some(false))
}

/// Pyrogram runs sync code on the client executor. Copy the live dispatch
/// context and resolve awaitables returned by sync callables on the worker loop.
pub(crate) fn runs_in_executor(callback: &Bound<'_, PyAny>) -> PyResult<bool> {
    let check = callback
        .py()
        .import("inspect")?
        .getattr("iscoroutinefunction")?;
    if check.call1((callback,))?.is_truthy()? {
        return Ok(false);
    }
    match callback.getattr_opt("__call__")? {
        Some(method) => Ok(!check.call1((method,))?.is_truthy()?),
        None => Ok(true),
    }
}

pub(crate) fn sdk_call<'py>(
    helpers: &Bound<'py, PyAny>,
    callback: &Bound<'py, PyAny>,
    args: &Bound<'py, PyTuple>,
    executor: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let py = helpers.py();
    if !executor {
        return helpers.call_method1("resolve", (callback.call1(args)?,));
    }
    let loop_ = py.import("asyncio")?.call_method0("get_running_loop")?;
    let run = py
        .import("contextvars")?
        .call_method0("copy_context")?
        .getattr("run")?;
    let mut call = vec![
        args.get_item(0)?.getattr("executor")?,
        run,
        callback.clone(),
    ];
    call.extend(args.iter());
    let pending = loop_.call_method1("run_in_executor", PyTuple::new(py, call)?)?;
    helpers.call_method1("then", (pending, helpers.getattr("resolve")?))
}

fn matches<'py>(
    helpers: &Bound<'py, PyAny>,
    filter: &Bound<'py, PyAny>,
    client: &Bound<'py, PyAny>,
    message: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if !filter.is_callable() {
        return helpers.call_method1("resolve", (true,));
    }
    sdk_call(
        helpers,
        filter,
        &PyTuple::new(client.py(), [client, message])?,
        runs_in_executor(filter)?,
    )
}

#[pyclass]
struct WaitClaim {
    wait: Py<PyAny>,
    handler: Option<Py<PyAny>>,
    helpers: Py<PyAny>,
    client: Py<PyAny>,
    message: Py<PyAny>,
}

#[pymethods]
impl WaitClaim {
    fn lock<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        listener_lock(self.wait.bind(py))
    }

    fn available(&self, py: Python<'_>) -> PyResult<bool> {
        Ok(
            listener_candidate(self.client.bind(py), self.message.bind(py))?
                .is_some_and(|v| v.is(self.wait.bind(py))),
        )
    }

    fn matches<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        matches(
            self.helpers.bind(py),
            &self.wait.bind(py).get_item("filters")?,
            self.client.bind(py),
            self.message.bind(py),
        )
    }

    fn accept(&self, py: Python<'_>) -> PyResult<bool> {
        let observer = py.None();
        claim_listener(
            self.handler.as_ref().unwrap_or(&observer).bind(py),
            self.client.bind(py),
            self.message.bind(py),
            self.wait.bind(py),
        )
    }

    fn checked<'py>(&self, py: Python<'py>, accepted: bool) -> PyResult<Bound<'py, PyAny>> {
        let Some(handler) = &self.handler else {
            return Ok(py.None().into_bound(py));
        };
        if accepted {
            return Ok(true.into_pyobject(py)?.to_owned().into_any());
        }
        matches(
            self.helpers.bind(py),
            &handler.getattr(py, "filters")?.into_bound(py),
            self.client.bind(py),
            self.message.bind(py),
        )
    }
}

fn check_wait<'py>(
    glue: &Bound<'py, PyModule>,
    helpers: &Bound<'py, PyAny>,
    handler: Option<&Bound<'py, PyAny>>,
    client: &Bound<'py, PyAny>,
    message: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = glue.py();
    let Some(wait) = listener_candidate(client, message)? else {
        return match handler {
            Some(handler) => matches(helpers, &handler.getattr("filters")?, client, message),
            None => helpers.call_method1("resolve", (py.None(),)),
        };
    };
    let claim = Bound::new(
        py,
        WaitClaim {
            wait: wait.unbind(),
            handler: handler.cloned().map(Bound::unbind),
            client: client.clone().unbind(),
            message: message.clone().unbind(),
            helpers: helpers.clone().unbind(),
        },
    )?;
    let pending = glue.call_method1("check_wait", (&claim,))?;
    helpers.call_method1("then", (pending, claim.getattr("checked")?))
}

pub(crate) fn observe_wait<'py>(
    glue: &Bound<'py, PyModule>,
    helpers: &Bound<'py, PyAny>,
    client: &Bound<'py, PyAny>,
    message: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    check_wait(glue, helpers, None, client, message)
}

#[pyfunction(name = "__init__", signature=(instance, callback, filters=None), text_signature="(self, callback, filters=None)")]
fn initialize(
    instance: &Bound<'_, PyAny>,
    callback: &Bound<'_, PyAny>,
    filters: Option<&Bound<'_, PyAny>>,
) -> PyResult<()> {
    instance.setattr("user_callback", callback)?;
    instance.call_method1(
        "old__init__",
        (instance.getattr("resolve_listener")?, filters),
    )?;
    Ok(())
}

#[pyfunction(
    pass_module,
    name = "check_",
    text_signature = "($module, self, client, update)"
)]
fn check_listener<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    client: &Bound<'py, PyAny>,
    update: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let helpers = module.getattr("helpers")?;
    let routed = module
        .getattr("route_check")?
        .call_method1("get", (py.None(),))?;
    if !routed.is_none()
        && routed.get_item(0)?.is(instance)
        && routed
            .get_item(1)?
            .is(&py.import("asyncio")?.call_method0("current_task")?)
    {
        return matches(&helpers, &instance.getattr("filters")?, client, update);
    }
    check_wait(
        &module.getattr("glue")?.downcast_into()?,
        &helpers,
        Some(instance),
        client,
        update,
    )
}

#[pyfunction(pass_module, text_signature = "($module, self, client, update)")]
fn check<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    client: &Bound<'py, PyAny>,
    update: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    // Instances constructed before the lease still dispatch a plain SDK callback.
    if !instance.hasattr("user_callback")? {
        return matches(
            &module.getattr("helpers")?,
            &instance.getattr("filters")?,
            client,
            update,
        );
    }
    check_listener(module, instance, client, update)
}

#[pyfunction(pass_module)]
fn routed_check<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    client: &Bound<'py, PyAny>,
    update: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    module.getattr("glue")?.call_method1(
        "check_routed_handler",
        (instance, client, update, module.getattr("route_check")?),
    )
}

// An empty SDK dispatcher can service listen(). Once a plugin supplies a
// wait-aware handler of this kind, its own check/callback pair owns delivery.
#[pyfunction(pass_module)]
pub(crate) fn check_fallback<'py>(
    module: &Bound<'py, PyModule>,
    fallback: &Bound<'py, PyAny>,
    client: &Bound<'py, PyAny>,
    message: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let helpers = module.getattr("helpers")?;
    if listener_candidate(client, message)?.is_none() {
        return helpers.call_method1("resolve", (false,));
    }
    let kind = fallback.get_type();
    let groups = client
        .getattr("dispatcher")?
        .getattr("groups")?
        .downcast_into::<PyDict>()?;
    for group in groups.values() {
        for handler in group.try_iter()? {
            let handler = handler?;
            if !handler.is(fallback)
                && handler.is_instance(&kind)?
                && handler.hasattr("user_callback")?
            {
                return helpers.call_method1("resolve", (false,));
            }
        }
    }
    check_wait(
        &module.getattr("glue")?.downcast_into()?,
        &helpers,
        Some(fallback),
        client,
        message,
    )
}

#[pyfunction]
pub(crate) fn continue_propagation(
    client: &Bound<'_, PyAny>,
    _message: &Bound<'_, PyAny>,
) -> PyResult<()> {
    Err(PyErr::from_value(
        client
            .py()
            .import("pyrogram")?
            .getattr("ContinuePropagation")?
            .call0()?,
    ))
}

#[pyfunction]
fn discard_result(_value: &Bound<'_, PyAny>) {}

#[pyfunction(pass_module)]
fn deliver<'py>(
    module: &Bound<'py, PyModule>,
    handler: &Bound<'py, PyAny>,
    args: &Bound<'py, PyTuple>,
    matched: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    if !matched.is_truthy()? {
        return Err(PyErr::from_value(
            py.import("pyrogram")?
                .getattr("ContinuePropagation")?
                .call0()?,
        ));
    }
    let callback = handler.getattr("user_callback")?;
    let helpers = module.getattr("helpers")?;
    let value = sdk_call(&helpers, &callback, args, runs_in_executor(&callback)?)?;
    helpers.call_method1("then", (value, wrap_pyfunction!(discard_result, py)?))
}

#[pyfunction(pass_module, name = "resolve_listener", signature=(instance, client, message, *args), text_signature="($module, self, client, message, *args)")]
fn resolve<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    client: &Bound<'py, PyAny>,
    message: &Bound<'py, PyAny>,
    args: &Bound<'py, PyTuple>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let claim = resolve_claim(instance, client, message)?;
    if claim == Some(true) {
        return Ok(py.None().into_bound(py));
    }
    let mut call = vec![client.clone(), message.clone()];
    call.extend(args.iter());
    let args = PyTuple::new(py, call)?;
    if claim.is_none() {
        return deliver(module, instance, &args, true.into_pyobject(py)?.as_any());
    }
    // A cancelled/replaced claim bypassed the user's ordinary filter.
    let helpers = module.getattr("helpers")?;
    let matched = matches(&helpers, &instance.getattr("filters")?, client, message)?;
    let invoke = py.import("functools")?.call_method1(
        "partial",
        (wrap_pyfunction!(deliver, module)?, instance, args),
    )?;
    helpers.call_method1("then", (matched, invoke))
}

const PATCHED: &[&str] = &["__init__", "check", "resolve_listener"];
const MODULE: &str = "pyromod.listen.listen";

fn descriptor<'py>(
    module: &Bound<'py, PyModule>,
    class: &str,
    name: &str,
    function: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let method = adapter(module, function, name != "__init__")?;
    method.setattr("__name__", name)?;
    method.setattr("__qualname__", format!("{class}.{name}"))?;
    method.setattr("__module__", MODULE)?;
    let annotations = PyDict::new(py);
    if name == "__init__" {
        annotations.set_item("callback", py.import("builtins")?.getattr("callable")?)?;
    } else if class == "MessageHandler" && matches!(name, "check" | "check_") {
        annotations.set_item("client", "Client")?;
        annotations.set_item("update", "Message")?;
    }
    method.setattr("__annotations__", annotations)?;
    crate::registration::finish_signature(&method)?;
    if PATCHED.contains(&name) {
        method.setattr("patchable", true)?;
        Ok(method)
    } else {
        py.import("builtins")?
            .call_method1("staticmethod", (method,))
    }
}

pub(super) fn install(patches: &mut Extensions, module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    module.setattr(
        "route_check",
        py.import("contextvars")?
            .getattr("ContextVar")?
            .call1(("pyromod_routed_check",))?,
    )?;
    let handlers = py.import("pyrogram.handlers")?;
    let exports = PyDict::new(py);
    let primary = handlers.getattr("MessageHandler")?;
    for class in ["MessageHandler", "EditedMessageHandler"] {
        let native = handlers.getattr(class)?;
        let methods = PyDict::new(py);
        for (name, function) in [
            ("__init__", wrap_pyfunction!(initialize, py)?),
            ("check", wrap_pyfunction!(check, module)?),
            ("resolve_listener", wrap_pyfunction!(resolve, module)?),
        ] {
            let backup = format!("old{name}");
            if !native.hasattr(backup.as_str())? {
                let original = native
                    .getattr_opt(name)?
                    .unwrap_or_else(|| py.None().into_bound(py));
                patches.set(&native, &backup, &original)?;
            }
            let method = if class == "EditedMessageHandler" && name != "check" {
                primary.getattr(name)?
            } else {
                descriptor(module, class, name, function.as_any())?
            };
            patches.set(&native, name, &method)?;
            methods.set_item(name, method)?;
        }
        if class == "MessageHandler" {
            for (name, function) in [
                ("check_", wrap_pyfunction!(check_listener, module)?),
                ("resolve_listener_", wrap_pyfunction!(resolve, module)?),
            ] {
                methods.set_item(name, descriptor(module, class, name, function.as_any())?)?;
            }
        }
        patches.set(
            &native,
            "_pagermaid_route_check",
            &adapter(
                module,
                wrap_pyfunction!(routed_check, module)?.as_any(),
                false,
            )?,
        )?;
        exports.set_item(class, methods)?;
    }
    patches.pyro_handlers = Some(exports.unbind());
    Ok(())
}

pub(super) fn expose(exports: &Bound<'_, PyDict>, views: &Bound<'_, PyDict>) -> PyResult<()> {
    let leaf = views.get_item("pyromod.listen.listen")?.unwrap();
    for (name, attrs) in exports.iter() {
        let class = leaf.getattr(name.downcast::<pyo3::types::PyString>()?)?;
        for (method, descriptor) in attrs.downcast::<PyDict>()?.iter() {
            class.setattr(method.downcast::<pyo3::types::PyString>()?, descriptor)?;
        }
    }
    Ok(())
}

/// The parent route already owns ordinary callback delivery. Unwrap only the
/// default bound resolver; a subclass or an explicitly replaced callback is user code.
pub(crate) fn route_callback<'py>(
    handler: &Bound<'py, PyAny>,
    native: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let callback = handler.getattr("callback")?;
    if callback
        .getattr_opt("__self__")?
        .is_some_and(|owner| owner.is(handler))
    {
        if let (Some(function), Some(resolver)) = (
            callback.getattr_opt("__func__")?,
            native.getattr_opt("resolve_listener")?,
        ) {
            if function.is(&resolver) {
                return handler.getattr("user_callback");
            }
        }
    }
    Ok(callback)
}
