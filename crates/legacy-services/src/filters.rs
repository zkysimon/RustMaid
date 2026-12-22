use pyo3::{
    prelude::*,
    types::{PyDict, PyModule},
};

fn authorized(
    module: &Bound<'_, PyModule>,
    message: &Bound<'_, PyAny>,
    permission: &Bound<'_, PyAny>,
) -> PyResult<bool> {
    let check = || -> PyResult<bool> {
        if !module.call_method0("status_sudo")?.is_truthy()? {
            return Ok(false);
        }
        let modify = module.getattr("pgm_telethon")?.is_truthy()?;
        let members = module.call_method0("get_sudo_list")?;
        let sender = crate::messaging::sender(message, modify)?;
        let principal = if members.contains(&sender)? {
            sender
        } else {
            let chat = crate::messaging::chat(message, modify)?;
            if !members.contains(&chat)? {
                return Ok(false);
            }
            chat
        };
        module
            .call_method1("enforce_permission", (principal, permission))?
            .is_truthy()
    };
    match check() {
        Err(err) if err.is_instance_of::<pyo3::exceptions::PyException>(module.py()) => Ok(false),
        result => result,
    }
}

#[pyfunction(pass_module)]
fn pyro_check(
    module: &Bound<'_, PyModule>,
    flt: &Bound<'_, PyAny>,
    _client: &Bound<'_, PyAny>,
    message: &Bound<'_, PyAny>,
) -> PyResult<bool> {
    authorized(module, message, &flt.getattr("permission")?)
}
#[pyfunction(pass_module, name = "sudo_filter")]
fn pyro_filter<'py>(
    module: &Bound<'py, PyModule>,
    permission: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let kwargs = PyDict::new(py);
    kwargs.set_item("permission", permission)?;
    let check = module
        .getattr("_async")?
        .call_method1("coroutine", (wrap_pyfunction!(pyro_check, module)?,))?;
    py.import("pyrogram.filters")?
        .call_method("create", (check,), Some(&kwargs))
}
#[pyfunction(pass_module)]
fn modify_check<'py>(
    module: &Bound<'py, PyModule>,
    permission: &Bound<'py, PyAny>,
    handler: &Bound<'py, PyAny>,
    context: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if context.getattr("via_bot_id")?.is_truthy()?
        || context.getattr("out")?.is_truthy()?
        || !authorized(module, context, permission)?
    {
        return Ok(module.py().None().into_bound(module.py()));
    }
    handler.call1((context,))
}
#[pyfunction(pass_module, name = "sudo_filter")]
fn modify_filter<'py>(
    module: &Bound<'py, PyModule>,
    permission: &Bound<'py, PyAny>,
    handler: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let run = module.py().import("functools")?.call_method1(
        "partial",
        (wrap_pyfunction!(modify_check, module)?, permission, handler),
    )?;
    module.getattr("_async")?.call_method1("coroutine", (run,))
}
#[pyfunction(pass_module)]
fn format_exc(module: &Bound<'_, PyModule>, e: &Bound<'_, PyAny>) -> PyResult<String> {
    if e.is_instance(&module.getattr("RPCError")?)? {
        if module.getattr("pgm_telethon")?.is_truthy()? {
            return Ok(format!("<code>API {}</code>", e.str()?));
        }
        let id = e.getattr("ID")?;
        let label = if id.is_truthy()? {
            id
        } else {
            e.getattr("NAME")?
        };
        let fields = PyDict::new(module.py());
        fields.set_item("value", e.getattr("value")?)?;
        let message = e
            .getattr("MESSAGE")?
            .call_method("format", (), Some(&fields))?;
        Ok(format!(
            "<code>API [{} {}] — {}</code>",
            e.getattr("CODE")?.str()?,
            label.str()?,
            message.str()?
        ))
    } else {
        Ok(format!(
            "<code>{}: {}</code>",
            e.get_type().name()?,
            e.str()?
        ))
    }
}
pub(crate) fn add(
    module: &Bound<'_, PyModule>,
    glue: &Bound<'_, PyAny>,
    modify: bool,
) -> PyResult<()> {
    let py = module.py();
    module.setattr(
        "RPCError",
        py.import(if modify {
            "telethon.errors"
        } else {
            "pyrogram.errors"
        })?
        .getattr("RPCError")?,
    )?;
    module.setattr("_async", glue)?;
    if modify {
        module.add_function(wrap_pyfunction!(modify_filter, module)?)?;
    } else {
        module.add_function(wrap_pyfunction!(pyro_filter, module)?)?;
    }
    module.add_function(wrap_pyfunction!(format_exc, module)?)?;
    crate::function_exports(module, glue, &["format_exc", "sudo_filter"])
}
