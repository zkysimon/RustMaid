//! Direct calls to the historical sudo decorator and chat preference listeners.
use super::{completed, view};
use crate::{annotate, export, function_exports, item};
use pyo3::{
    exceptions::{PyTypeError, PyValueError},
    prelude::*,
    types::{PyBool, PyDict, PyInt},
};

fn awaitable<'py>(value: Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    if !value
        .py()
        .import("inspect")?
        .call_method1("isawaitable", (&value,))?
        .is_truthy()?
    {
        return Err(PyTypeError::new_err(format!(
            "object {} can't be used in 'await' expression",
            value.get_type().name()?
        )));
    }
    Ok(value)
}

#[pyfunction(pass_module)]
fn permitted<'py>(
    module: &Bound<'py, PyModule>,
    func: &Bound<'py, PyAny>,
    message: &Bound<'py, PyAny>,
    peer_id: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if module.call_method0("get_sudo_list")?.contains(peer_id)? {
        return awaitable(func.call1((message,))?);
    }
    let reason = module.call_method1("lang", ("sudo_no",))?;
    awaitable(module.call_method1("edit_delete", (message, format!("__{reason}__")))?)
}

#[pyfunction(pass_module)]
fn guarded<'py>(
    module: &Bound<'py, PyModule>,
    length: &Bound<'py, PyAny>,
    check_permission: &Bound<'py, PyAny>,
    func: &Bound<'py, PyAny>,
    message: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    if message
        .getattr("parameter")?
        .len()?
        .into_pyobject(py)?
        .as_any()
        .ne(length)?
    {
        let reason = module.call_method1("lang", ("arg_error",))?;
        return awaitable(module.call_method1("edit_delete", (message, reason))?);
    }
    if !check_permission.is_truthy()? {
        return awaitable(func.call1((message,))?);
    }
    let after = py.import("functools")?.call_method1(
        "partial",
        (wrap_pyfunction!(permitted, module)?, func, message),
    )?;
    module.getattr("_async")?.call_method1(
        "then",
        (
            awaitable(module.call_method1("resolve_id", (message,))?)?,
            after,
        ),
    )
}

#[pyfunction(pass_module)]
fn decorate<'py>(
    module: &Bound<'py, PyModule>,
    length: &Bound<'py, PyAny>,
    check_permission: &Bound<'py, PyAny>,
    func: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let call = module.py().import("functools")?.call_method1(
        "partial",
        (
            wrap_pyfunction!(guarded, module)?,
            length,
            check_permission,
            func,
        ),
    )?;
    let wrapper = module
        .getattr("_async")?
        .call_method1("coroutine", (call,))?;
    wrapper.setattr("__module__", module.name()?)?;
    wrapper.setattr("__name__", "wrapper")?;
    wrapper.setattr(
        "__qualname__",
        "check_parameter_length.<locals>.decorator.<locals>.wrapper",
    )?;
    annotate(
        &wrapper,
        Some(("message", &module.getattr("Message")?)),
        None,
    )?;
    Ok(wrapper)
}

#[pyfunction(pass_module)]
fn check_parameter_length<'py>(
    module: &Bound<'py, PyModule>,
    length: &Bound<'py, PyAny>,
    check_permission: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let call = module.py().import("functools")?.call_method1(
        "partial",
        (
            wrap_pyfunction!(decorate, module)?,
            length,
            check_permission,
        ),
    )?;
    let decorator = module
        .getattr("_async")?
        .call_method1("function_adapter", (call,))?;
    decorator.setattr("__module__", module.name()?)?;
    decorator.setattr("__name__", "decorator")?;
    decorator.setattr("__qualname__", "check_parameter_length.<locals>.decorator")?;
    Ok(decorator)
}

fn active(module: &Bound<'_, PyModule>, prefix: &str, chat: &Bound<'_, PyAny>) -> PyResult<bool> {
    module
        .getattr("sqlite")?
        .call_method1("get", (format!("{prefix}.chat_id.{chat}"),))?
        .is_truthy()
}

fn discard<'py>(
    module: &Bound<'py, PyModule>,
    pending: Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    module.getattr("_async")?.call_method1(
        "then",
        (awaitable(pending)?, wrap_pyfunction!(completed, module)?),
    )
}

#[pyfunction(name = "set_read_acknowledgement", pass_module)]
fn pyro_read<'py>(
    module: &Bound<'py, PyModule>,
    client: &Bound<'py, PyAny>,
    message: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let chat = message.getattr("chat")?.getattr("id")?;
    if !active(module, "ghosted", &chat)? {
        return Ok(module.py().None().into_bound(module.py()));
    }
    discard(module, client.call_method1("read_chat_history", (chat,))?)
}

#[pyfunction(name = "set_read_acknowledgement", pass_module)]
fn modify_read<'py>(
    module: &Bound<'py, PyModule>,
    context: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let chat = context.getattr("chat_id")?;
    if !active(module, "ghosted", &chat)? {
        return Ok(py.None().into_bound(py));
    }
    let pending = match context
        .getattr("client")?
        .call_method1("send_read_acknowledge", (chat,))
    {
        Err(e) if e.is_instance_of::<PyValueError>(py) => return Ok(py.None().into_bound(py)),
        result => result?,
    };
    let opts = PyDict::new(py);
    opts.set_item("exceptions", py.get_type::<PyValueError>())?;
    let ignore = wrap_pyfunction!(completed, module)?;
    module.getattr("_async")?.call_method(
        "then",
        (awaitable(pending)?, &ignore, &ignore),
        Some(&opts),
    )
}

fn remove<'py>(
    module: &Bound<'py, PyModule>,
    message: &Bound<'py, PyAny>,
    chat: Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if !active(module, "denied", &chat)? {
        return Ok(module.py().None().into_bound(module.py()));
    }
    discard(module, message.call_method0("safe_delete")?)
}

#[pyfunction(name = "message_removal", pass_module)]
fn pyro_remove<'py>(
    module: &Bound<'py, PyModule>,
    message: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    remove(module, message, message.getattr("chat")?.getattr("id")?)
}

#[pyfunction(name = "message_removal", pass_module)]
fn modify_remove<'py>(
    module: &Bound<'py, PyModule>,
    context: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    remove(module, context, context.getattr("chat_id")?)
}

#[pyfunction(pass_module)]
fn notify_removal<'py>(
    module: &Bound<'py, PyModule>,
    client: &Bound<'py, PyAny>,
    message: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let _ = client;
    pyro_remove(module, message)
}

pub(super) fn install<'py>(
    py: Python<'py>,
    modules: &Bound<'py, PyDict>,
    glue: &Bound<'py, PyAny>,
    modify: bool,
) -> PyResult<()> {
    let sudo = view(py, modules, "sudo")?;
    sudo.setattr("_async", glue)?;
    export(
        &sudo,
        &item(modules, "pagermaid.utils")?,
        &["lang", "edit_delete"],
    )?;
    export(
        &sudo,
        &item(modules, "pagermaid.dependence")?,
        &["get_sudo_list"],
    )?;
    export(&sudo, &item(modules, "pagermaid.enums")?, &["Message"])?;
    let resolve = sudo.getattr("from_msg_get_sudo_id")?;
    if modify {
        sudo.setattr("resolve_id", resolve)?;
    } else {
        let lookup = glue.call_method1("coroutine", (resolve,))?;
        lookup.setattr("__name__", "resolve_id")?;
        lookup.setattr("__qualname__", "resolve_id")?;
        sudo.setattr("resolve_id", lookup)?;
    }
    sudo.add_function(wrap_pyfunction!(check_parameter_length, &sudo)?)?;
    function_exports(&sudo, glue, &["check_parameter_length"])?;
    let factory = sudo.getattr("check_parameter_length")?;
    annotate(
        &factory,
        Some(("length", py.get_type::<PyInt>().as_any())),
        None,
    )?;
    annotate(
        &factory,
        Some(("check_permission", py.get_type::<PyBool>().as_any())),
        None,
    )?;

    let avoid = view(py, modules, "avoid")?;
    avoid.setattr("_async", glue)?;
    export(&avoid, &item(modules, "pagermaid.dependence")?, &["sqlite"])?;
    let callbacks = avoid.getattr("_command_callbacks")?;
    let (read, delete) = if modify {
        (
            wrap_pyfunction!(modify_read, &avoid)?,
            wrap_pyfunction!(modify_remove, &avoid)?,
        )
    } else {
        (
            wrap_pyfunction!(pyro_read, &avoid)?,
            wrap_pyfunction!(pyro_remove, &avoid)?,
        )
    };
    for function in [read, delete] {
        let callback = glue.call_method1("coroutine", (&function,))?;
        let name = function.getattr("__name__")?;
        // Also expose the SDK callback form to standalone service_modules callers.
        let handler = if !modify && name.eq("message_removal")? {
            glue.call_method1("coroutine", (wrap_pyfunction!(notify_removal, &avoid)?,))?
        } else {
            glue.call_method1("coroutine", (&function,))?
        };
        callback.setattr("handler", handler)?;
        callbacks.set_item(name, (callback, py.None()))?;
    }
    Ok(())
}
