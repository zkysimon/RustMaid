use super::*;
use pyo3::exceptions::PyKeyError;
use std::collections::BTreeMap;

pub(super) fn install(module: &Bound<'_, PyModule>, modules: &Bound<'_, PyDict>) -> PyResult<()> {
    models::fields(
        module,
        "Alias",
        None,
        &[("command", "str", None), ("alias", "str", None)],
    )?;
    module.setattr("_reload", item(modules, "pagermaid.common.reload")?)?;
    let owner = plain_class(module, "AliasManager")?;
    bind(
        module,
        &owner,
        "__init__",
        wrap_pyfunction!(initialize, module)?,
        Call::Method,
    )?;
    macro_rules! add {
        ($func:ident,$kind:ident) => {
            bind(
                module,
                &owner,
                stringify!($func),
                wrap_pyfunction!($func, module)?,
                Call::$kind,
            )?
        };
    }
    add!(get_all_alias, Method);
    add!(get_all_alias_dict, Method);
    add!(get_all_alias_text, Method);
    add!(test_alias, Method);
    add!(save, Static);
    add!(add_alias, Static);
    add!(delete_alias, Static);
    add!(save_from_web, AsyncStatic);
    Ok(())
}

fn sync(module: &Bound<'_, PyModule>, service: &Services) -> PyResult<BTreeMap<String, String>> {
    let aliases = service.aliases().map_err(service_error)?;
    let config = module.getattr("Config")?.getattr("alias_dict")?;
    config.call_method0("clear")?;
    config.call_method1("update", (&aliases,))?;
    Ok(aliases)
}

#[pyfunction(pass_module)]
fn initialize(module: &Bound<'_, PyModule>, this: &Bound<'_, PyAny>) -> PyResult<()> {
    let ty = module.getattr("Alias")?;
    let list = PyList::empty(module.py());
    for (command, alias) in sync(module, instance(module)?.services()?)? {
        let kw = PyDict::new(module.py());
        kw.set_item("command", command)?;
        kw.set_item("alias", alias)?;
        list.append(ty.call((), Some(&kw))?)?;
    }
    this.setattr("alias_list", list)
}

#[pyfunction]
fn get_all_alias<'py>(this: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    this.getattr("alias_list")
}

#[pyfunction]
fn get_all_alias_dict<'py>(this: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyList>> {
    let result = PyList::empty(this.py());
    for row in get_all_alias(this)?.try_iter()? {
        result.append(row?.call_method0("model_dump")?)?;
    }
    Ok(result)
}

#[pyfunction]
fn get_all_alias_text(this: &Bound<'_, PyAny>) -> PyResult<String> {
    let mut lines = Vec::new();
    for row in get_all_alias(this)?.try_iter()? {
        let row = row?;
        let command: String = row.getattr("command")?.extract()?;
        let alias: String = row.getattr("alias")?.extract()?;
        lines.push(format!("\u{60}{command}\u{60} > \u{60}{alias}\u{60}"));
    }
    Ok(lines.join("\n"))
}

#[pyfunction]
fn test_alias(this: &Bound<'_, PyAny>, message: &str) -> PyResult<String> {
    let command = message.split_once(' ').map_or(message, |(c, _)| c);
    for row in get_all_alias(this)?.try_iter()? {
        let row = row?;
        if row.getattr("command")?.extract::<String>()? == command {
            return Ok(row.getattr("alias")?.extract::<String>()? + &message[command.len()..]);
        }
    }
    Ok(message.to_owned())
}

#[pyfunction(pass_module)]
fn save(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let rows = module.getattr("Config")?.getattr("alias_dict")?.extract()?;
    let state = instance(module)?;
    let service = state.services()?;
    service.replace_aliases(&rows).map_err(service_error)?;
    sync(module, service)?;
    Ok(())
}

#[pyfunction(pass_module)]
fn add_alias(module: &Bound<'_, PyModule>, source_command: &str, to_command: &str) -> PyResult<()> {
    let state = instance(module)?;
    let service = state.services()?;
    service
        .set_alias(source_command, to_command)
        .map_err(service_error)?;
    sync(module, service)?;
    Ok(())
}

#[pyfunction(pass_module)]
fn delete_alias(module: &Bound<'_, PyModule>, source_command: &str) -> PyResult<()> {
    let state = instance(module)?;
    let service = state.services()?;
    if !service
        .delete_alias(source_command)
        .map_err(service_error)?
    {
        return Err(PyKeyError::new_err(source_command.to_owned()));
    }
    sync(module, service)?;
    Ok(())
}

#[pyfunction(pass_module)]
fn replace_web(module: &Bound<'_, PyModule>, data: &Bound<'_, PyAny>) -> PyResult<()> {
    let mut entries = BTreeMap::new();
    let ty = module.getattr("Alias")?;
    for row in data.try_iter()? {
        let row = ty.call((), Some(row?.downcast::<PyDict>()?))?;
        entries.insert(
            row.getattr("command")?.extract()?,
            row.getattr("alias")?.extract()?,
        );
    }
    let state = instance(module)?;
    let service = state.services()?;
    let writer = service.clone();
    module
        .py()
        .allow_threads(move || writer.replace_aliases(&entries))
        .map_err(service_error)?;
    sync(module, service)?;
    Ok(())
}

#[pyfunction]
fn discard_receipt(_receipt: &Bound<'_, PyAny>) {}

#[pyfunction(pass_module)]
fn reload_after_save<'py>(
    module: &Bound<'py, PyModule>,
    _saved: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let pending = module.getattr("_reload")?.call_method0("reload_all")?;
    module.getattr("_async")?.call_method1(
        "then",
        (pending, wrap_pyfunction!(discard_receipt, module.py())?),
    )
}

#[pyfunction(pass_module)]
fn save_from_web<'py>(
    module: &Bound<'py, PyModule>,
    data: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let pending = module
        .py()
        .import("asyncio")?
        .call_method1("to_thread", (wrap_pyfunction!(replace_web, module)?, data))?;
    // Reload on the original SDK loop, with its live parent dispatch context.
    module.getattr("_async")?.call_method1(
        "then",
        (pending, wrap_pyfunction!(reload_after_save, module)?),
    )
}
