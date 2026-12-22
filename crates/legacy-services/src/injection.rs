use crate::{export, function_exports, insert_module, item, new_module};
use pyo3::{
    prelude::*,
    types::{PyDict, PyList, PyModule},
};

#[pyfunction(pass_module,signature=(message,function,**data))]
fn inject<'py>(
    module: &Bound<'py, PyModule>,
    message: &Bound<'py, PyAny>,
    function: &Bound<'py, PyAny>,
    data: Option<&Bound<'py, PyDict>>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let sig = match py.import("inspect")?.call_method1("signature", (function,)) {
        Ok(value) => value,
        Err(err) if err.is_instance_of::<pyo3::exceptions::PyException>(py) => {
            return Ok(py.None().into_bound(py))
        }
        Err(err) => return Err(err),
    };
    let provider = module.getattr("services")?;
    let values = data
        .map(|d| d.copy())
        .transpose()?
        .unwrap_or_else(|| PyDict::new(py));
    let names = module.getattr("MESSAGE_PARAMETER_NAMES")?;
    for param in sig
        .getattr("parameters")?
        .call_method0("values")?
        .try_iter()?
    {
        let param = param?;
        let name = param.getattr("name")?;
        if values.contains(&name)? {
            continue;
        }
        let annotation = param.getattr("annotation")?;
        let label = annotation
            .getattr("__name__")
            .unwrap_or(annotation)
            .extract::<String>()
            .unwrap_or_default();
        let mut value = if label == "Message" {
            message.clone()
        } else {
            provider.call_method1("get", (label,))?
        };
        if value.is_none() {
            value = if names.contains(&name)? {
                message.clone()
            } else {
                provider.call_method1("get", (name.call_method0("capitalize")?,))?
            };
        }
        values.set_item(name, value)?;
    }
    Ok(values.into_any())
}

pub(crate) fn install<'py>(
    py: Python<'py>,
    modules: &Bound<'py, PyDict>,
    shared: &Bound<'py, PyDict>,
    modify: bool,
) -> PyResult<()> {
    let module = new_module(py, "pagermaid.inject")?;
    module.setattr("services", item(modules, "pagermaid.services")?)?;
    if modify {
        module.setattr("MESSAGE_PARAMETER_NAMES", ("message", "context"))?;
    } else {
        module.setattr("MESSAGE_PARAMETER_NAMES", ("message",))?;
    }
    module.add_function(wrap_pyfunction!(inject, &module)?)?;
    function_exports(
        &module,
        &item(modules, "pagermaid.static")?.getattr("_async")?,
        &["inject"],
    )?;
    insert_module(modules, &module)?;

    // These are the original runtime NewType objects. Calling either on a
    // callback returns it unchanged, as Python's typing contract requires.
    let aliases = match shared.get_item("_command_aliases")? {
        Some(module) => module.downcast_into::<PyModule>()?,
        None => {
            let module = new_module(py, "pagermaid.enums.command")?;
            let t = py.import("typing")?;
            let any = t.getattr("Any")?;
            let callable = t.getattr("Callable")?;
            let future = t.getattr("Awaitable")?.get_item(&any)?;
            let func = t.call_method1(
                "NewType",
                (
                    "CommandHandlerFunc",
                    callable.get_item((PyList::new(py, [&any, &any])?, future))?,
                ),
            )?;
            let handler = t.call_method1("ForwardRef", ("CommandHandler",))?;
            let arg = t.getattr("Union")?.get_item((&handler, &func))?;
            let decorator = t.call_method1(
                "NewType",
                (
                    "CommandHandlerDecorator",
                    callable.get_item((PyList::new(py, [arg])?, handler))?,
                ),
            )?;
            func.setattr("__module__", "pagermaid.enums.command")?;
            decorator.setattr("__module__", "pagermaid.enums.command")?;
            module.setattr("CommandHandlerFunc", func)?;
            module.setattr("CommandHandlerDecorator", decorator)?;
            shared.set_item("_command_aliases", &module)?;
            module
        }
    };
    let command = new_module(py, "pagermaid.enums.command")?;
    export(
        &command,
        &aliases,
        &["CommandHandlerFunc", "CommandHandlerDecorator"],
    )?;
    insert_module(modules, &command)
}
