use pyo3::{
    exceptions::PyTypeError,
    prelude::*,
    types::{PyDict, PyList, PyModule, PyTuple},
};

use crate::{class, item, new_module};

const HOOKS: &[(&str, &str, &str)] = &[
    ("on_startup", "startup", "startup"),
    ("on_shutdown", "shutdown", "shutdown"),
    ("command_preprocessor", "command_pre", "command_pre"),
    ("command_postprocessor", "command_post", "command_post"),
    ("process_error", "process_error_exec", "process_error"),
    ("load_success", "load_success_exec", "load_plugins_finished"),
    ("reload_preprocessor", "reload_pre_exec", "reload_pre"),
];

#[pyfunction]
fn register<'py>(
    callbacks: &Bound<'py, PyAny>,
    function: Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if !function.is_callable() {
        return Err(PyTypeError::new_err("expected a hook callback"));
    }
    callbacks.call_method1("add", (&function,))?;
    Ok(function)
}

#[pyfunction]
fn decorator<'py>(callbacks: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let py = callbacks.py();
    py.import("functools")?
        .call_method1("partial", (wrap_pyfunction!(register, py)?, callbacks))
}

fn hook_provider<'py>(
    module: &Bound<'py, PyModule>,
    callback: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let function = callback
        .getattr("__func__")
        .unwrap_or_else(|_| callback.clone());
    let dialect = function
        .getattr("__globals__")
        .ok()
        .and_then(|globals| globals.call_method1("get", ("__pagermaid_dialect__",)).ok())
        .and_then(|v| v.extract::<String>().ok());
    let providers = module.getattr("_services")?.downcast_into::<PyDict>()?;
    if let Some(name) = dialect {
        return item(&providers, &name);
    }
    if let Some(pyro) = providers.get_item("pyro")? {
        return Ok(pyro);
    }
    item(&providers, "modify")
}

fn hook_call<'py>(
    module: &Bound<'py, PyModule>,
    callback: Bound<'py, PyAny>,
    context: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyTuple>> {
    let py = module.py();
    let provider = hook_provider(module, &callback)?;
    let args = PyList::empty(py);
    let kwargs = PyDict::new(py);
    let sig = match py
        .import("inspect")?
        .call_method1("signature", (&callback,))
    {
        Ok(sig) => sig,
        Err(err)
            if err.is_instance_of::<PyTypeError>(py)
                || err.is_instance_of::<pyo3::exceptions::PyValueError>(py) =>
        {
            // Opaque callables get the same no-argument fallback as legacy inject().
            return PyTuple::new(py, [callback, args.into_any(), kwargs.into_any()]);
        }
        Err(err) => return Err(err),
    };
    let empty = sig.getattr("empty")?;
    for parameter in sig
        .getattr("parameters")?
        .call_method0("values")?
        .try_iter()?
    {
        let parameter = parameter?;
        let kind: u8 = parameter.getattr("kind")?.extract()?;
        if matches!(kind, 2 | 4) {
            continue;
        }
        let name: String = parameter.getattr("name")?.extract()?;
        let annotation = parameter.getattr("annotation")?;
        let label = annotation
            .getattr("__name__")
            .unwrap_or(annotation)
            .extract::<String>()
            .unwrap_or_default();
        let label = label
            .trim_matches(['\'', '"'])
            .rsplit('.')
            .next()
            .unwrap_or("");
        let value = if let Some(value) = context.get_item(&name)? {
            Some(value)
        } else if matches!(label, "Message" | "Event")
            || matches!(name.as_str(), "context" | "event" | "msg")
        {
            context.get_item("message")?
        } else {
            let typed = provider.call_method1("get", (label,))?;
            if typed.is_none() {
                let service_name = match name.as_str() {
                    "bot" | "client" => "Bot",
                    "sqlite" => "SqliteDict",
                    "scheduler" => "AsyncIOScheduler",
                    "logger" | "logs" => "Logger",
                    "config" => "Config",
                    _ => "",
                };
                match service_name {
                    "Config" => Some(module.getattr("Config")?),
                    "" if label == "Config" => Some(module.getattr("Config")?),
                    "" => None,
                    key => Some(provider.call_method1("get", (key,))?),
                }
            } else {
                Some(typed)
            }
        };
        if let Some(value) = value {
            if kind == 0 {
                args.append(value)?;
            } else {
                kwargs.set_item(&name, value)?;
            }
        } else if parameter.getattr("default")?.is(&empty) {
            return Err(PyTypeError::new_err(format!(
                "cannot inject hook argument {name}"
            )));
        } else if kind == 0 {
            args.append(parameter.getattr("default")?)?;
        }
    }
    PyTuple::new(py, [callback, args.into_any(), kwargs.into_any()])
}

fn sync_permissions(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let bridge = module.getattr("_bridge")?;
    if !bridge.hasattr("runtime")? {
        return Ok(());
    }
    let roles = module.getattr("_roles")?;
    let permissions = roles.getattr("all_permissions")?;
    let mut known = std::collections::HashSet::<String>::new();
    for entry in permissions.try_iter()? {
        known.insert(entry?.getattr("name")?.extract()?);
    }
    for row in bridge
        .getattr("runtime")?
        .call_method0("registrations")?
        .try_iter()?
    {
        let row = row?.downcast_into::<PyDict>()?;
        if let Some(name) = row
            .get_item("permission")?
            .and_then(|v| v.extract::<String>().ok())
        {
            if known.insert(name.clone()) {
                permissions
                    .call_method1("append", (roles.call_method1("Permission", (name,))?,))?;
            }
        }
    }
    Ok(())
}

#[pyfunction(pass_module)]
fn lifecycle<'py>(module: &Bound<'py, PyModule>, phase: &str) -> PyResult<Bound<'py, PyAny>> {
    if matches!(phase, "load_plugins_finished" | "startup") {
        sync_permissions(module)?;
        let scheduler = module.getattr("scheduler")?;
        if !scheduler.getattr("running")?.is_truthy()? {
            scheduler.call_method0("start")?;
        }
    }
    run(module, phase, &PyDict::new(module.py()))
}
#[pyfunction(pass_module)]
fn shutdown<'py>(
    module: &Bound<'py, PyModule>,
    message: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let ctx = PyDict::new(module.py());
    ctx.set_item("message", message)?;
    run(module, "shutdown", &ctx)
}
#[pyfunction(pass_module)]
fn command_hooks<'py>(
    module: &Bound<'py, PyModule>,
    phase: &str,
    message: &Bound<'py, PyAny>,
    command: &Bound<'py, PyAny>,
    sub_command: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let ctx = PyDict::new(module.py());
    ctx.set_item("message", message)?;
    ctx.set_item("command", command)?;
    ctx.set_item("sub_command", sub_command)?;
    run(module, phase, &ctx)
}
#[pyfunction(pass_module)]
fn process_error<'py>(
    module: &Bound<'py, PyModule>,
    message: &Bound<'py, PyAny>,
    command: &Bound<'py, PyAny>,
    exc_info: &Bound<'py, PyAny>,
    exc_format: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let ctx = PyDict::new(module.py());
    ctx.set_item("message", message)?;
    ctx.set_item("command", command)?;
    ctx.set_item("exc_info", exc_info)?;
    ctx.set_item("exc_format", exc_format)?;
    run(module, "process_error", &ctx)
}

fn run<'py>(
    module: &Bound<'py, PyModule>,
    phase: &str,
    context: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let callbacks = module.getattr("hook_functions")?.get_item(phase)?;
    let snapshot = PyTuple::new(py, callbacks.try_iter()?.collect::<PyResult<Vec<_>>>()?)?;
    let calls = PyList::empty(py);
    for callback in snapshot {
        match hook_call(module, callback, context) {
            Ok(call) => calls.append(call)?,
            Err(error) => {
                module
                    .getattr("logs")?
                    .call_method1("error", (format!("[{phase}] {error}"),))?;
            }
        }
    }
    let scheduler = module.getattr("scheduler")?;
    let glue = module.getattr("_async")?;
    let pending = glue.call_method1("run_hooks", (calls,))?;
    let partial = py.import("functools")?.getattr("partial")?;
    let message = context.call_method1("get", ("message",))?;
    let finish = partial.call1((module.getattr("_finish_hooks")?, phase, message))?;
    let options = PyDict::new(py);
    if phase == "shutdown" && scheduler.getattr("running")?.is_truthy()? {
        options.set_item(
            "cleanup",
            partial.call1((scheduler.getattr("shutdown")?, false))?,
        )?;
    }
    glue.call_method("then", (pending, finish), Some(&options))
}

#[pyfunction(pass_module, name = "_finish_hooks")]
fn finish(
    module: &Bound<'_, PyModule>,
    phase: &str,
    message: &Bound<'_, PyAny>,
    results: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let py = module.py();
    let base = py.import("builtins")?.getattr("BaseException")?;
    let exception = py.import("builtins")?.getattr("Exception")?;
    if matches!(phase, "command_pre" | "command_post" | "process_error") {
        let stops = module.getattr("_stops")?;
        for result in results.try_iter()? {
            let result = result?;
            if result.is_instance(&stops)? {
                let telethon = message.is_instance(
                    &py.import("telethon.events.common")?
                        .getattr("EventCommon")?,
                )?;
                let signal = stops.get_item(usize::from(telethon))?;
                if result.is_instance(&signal)? {
                    return Err(PyErr::from_value(result));
                }
                let error = PyErr::from_value(signal.call0()?);
                error.set_cause(py, Some(PyErr::from_value(result)));
                return Err(error);
            }
        }
    }
    for result in results.try_iter()? {
        let result = result?;
        if !result.is_instance(&base)? {
            continue;
        }
        if !result.is_instance(&exception)? {
            return Err(PyErr::from_value(result));
        }
        module
            .getattr("logs")?
            .call_method1("error", (format!("[{phase}] {}", result.str()?),))?;
    }
    Ok(())
}

pub(crate) fn add_views<'py>(
    py: Python<'py>,
    modules: &Bound<'py, PyDict>,
    services: &Bound<'py, PyModule>,
    modify: bool,
) -> PyResult<()> {
    let shared = item(modules, "pagermaid.static")?;
    let dialect = if modify { "modify" } else { "pyro" };
    if let Ok(module) = shared.getattr("_hooks") {
        module.getattr("_services")?.set_item(dialect, services)?;
        return modules.set_item("pagermaid.hook", module);
    }
    let module = new_module(py, "pagermaid.hook")?;
    module.setattr("_bridge", item(modules, "pagermaid")?.getattr("_bridge")?)?;
    module.setattr("_roles", item(modules, "pagermaid.group_manager")?)?;
    let providers = PyDict::new(py);
    providers.set_item(dialect, services)?;
    module.setattr("_services", providers)?;
    module.setattr("_async", shared.getattr("_async")?)?;
    module.setattr(
        "_stops",
        (
            py.import("pyrogram")?.getattr("StopPropagation")?,
            py.import("telethon.events")?.getattr("StopPropagation")?,
        ),
    )?;
    module.setattr(
        "Config",
        item(modules, "pagermaid.config")?.getattr("Config")?,
    )?;
    let phases = shared.getattr("hook_functions")?;
    module.setattr("hook_functions", &phases)?;
    module.setattr("scheduler", services.getattr("scheduler")?)?;
    module.setattr("logs", services.getattr("logs")?)?;
    module.add_function(wrap_pyfunction!(finish, &module)?)?;

    let decorate = wrap_pyfunction!(decorator, &module)?;
    let partial = py.import("functools")?.getattr("partial")?;
    let builtin = py.import("builtins")?;
    let object = builtin.getattr("object")?;
    let hook = PyDict::new(py);
    let runner = PyDict::new(py);
    for attrs in [&hook, &runner] {
        attrs.set_item("__module__", "pagermaid.hook")?;
    }
    for &(factory, method, phase) in HOOKS {
        let dec = partial.call1((&decorate, phases.get_item(phase)?))?;
        hook.set_item(factory, builtin.call_method1("staticmethod", (dec,))?)?;
        let action = match phase {
            "command_pre" | "command_post" => {
                partial.call1((wrap_pyfunction!(command_hooks, &module)?, phase))?
            }
            "process_error" => wrap_pyfunction!(process_error, &module)?.into_any(),
            "shutdown" => wrap_pyfunction!(shutdown, &module)?.into_any(),
            _ => partial.call1((wrap_pyfunction!(lifecycle, &module)?, phase))?,
        };
        let coroutine = module
            .getattr("_async")?
            .call_method1("coroutine", (action,))?;
        runner.set_item(method, builtin.call_method1("staticmethod", (coroutine,))?)?;
    }
    module.setattr("Hook", class(py, "Hook", &object, &hook)?)?;
    module.setattr("HookRunner", class(py, "HookRunner", &object, &runner)?)?;
    shared.setattr("_hooks", &module)?;
    modules.set_item("pagermaid.hook", module)
}
