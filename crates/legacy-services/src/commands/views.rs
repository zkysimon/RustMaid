//! service_modules builds the import tree before the facade assigns an Owner.
//! Bind through its CommandHandler constructor on first lookup, just as the
//! historical Modify module materialized command views on first import.

use crate::item;
use pyo3::{
    exceptions::PyAttributeError,
    prelude::*,
    types::{PyDict, PyList, PyModule},
};

pub(super) fn scope<'py>(
    py: Python<'py>,
    modules: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyDict>> {
    let scope = PyDict::new(py);
    scope.set_item("types", item(modules, "pagermaid.enums.command")?)?;
    scope.set_item("pagermaid", item(modules, "pagermaid")?)?;
    Ok(scope)
}

pub(super) fn install(
    module: &Bound<'_, PyModule>,
    scope: &Bound<'_, PyDict>,
    callbacks: &Bound<'_, PyDict>,
) -> PyResult<()> {
    module.setattr("_command_scope", scope)?;
    module.setattr("_command_callbacks", callbacks)?;
    module.add_function(wrap_pyfunction!(names, module)?)?;
    module.add_function(wrap_pyfunction!(resolve, module)?)?;
    Ok(())
}

#[pyfunction(pass_module, name = "__dir__")]
fn names(module: &Bound<'_, PyModule>) -> PyResult<Vec<String>> {
    let mut names = module.dict().keys().extract::<Vec<String>>()?;
    names.extend(
        module
            .getattr("_command_callbacks")?
            .downcast::<PyDict>()?
            .keys()
            .extract::<Vec<String>>()?,
    );
    names.sort();
    names.dedup();
    Ok(names)
}

fn factory<'py>(
    py: Python<'py>,
    scope: &Bound<'py, PyDict>,
    direct: &Bound<'py, PyAny>,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    if let Some(cached) = scope.get_item("factory")? {
        return Ok(Some(cached));
    }
    let types = item(scope, "types")?;
    let root = item(scope, "pagermaid")?;
    // Standalone service consumers can call the coroutine without a registrar.
    // A lookup during initialization must not cache an unowned handler.
    if !types.hasattr("CommandHandler")? || !root.hasattr("listener")? {
        return Ok(None);
    }
    let listener = root.getattr("listener")?;
    if !listener.hasattr("listener")? {
        return Ok(None);
    }
    let owner_method = py
        .import("inspect")?
        .call_method1("unwrap", (listener.getattr("listener")?,))?;
    let globals = direct
        .getattr("__globals__")?
        .downcast::<PyDict>()?
        .copy()?;
    // This is the same callback-global contract used for plugin-defined handlers.
    // Each plugin has its own dictionary. The shared async glue stays untouched.
    let owner = owner_method.getattr("__self__")?;
    globals.set_item("__pagermaid_owner__", &owner)?;
    let factory = (owner.getattr("_builtin_command")?, globals)
        .into_pyobject(py)?
        .into_any();
    scope.set_item("factory", &factory)?;
    Ok(Some(factory))
}

#[pyfunction(pass_module, name = "__getattr__")]
fn resolve<'py>(module: &Bound<'py, PyModule>, name: &str) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    if name == "__all__" {
        let mut public = names(module)?;
        public.retain(|name| !name.starts_with('_'));
        return Ok(PyList::new(py, public)?.into_any());
    }
    let callbacks = module.getattr("_command_callbacks")?;
    let Some(parts) = callbacks.downcast::<PyDict>()?.get_item(name)? else {
        return Err(PyAttributeError::new_err(name.to_owned()));
    };
    let direct = parts.get_item(0)?;
    let scope = module
        .getattr("_command_scope")?
        .downcast_into::<PyDict>()?;
    let Some(factory) = factory(py, &scope, &direct)? else {
        return Ok(direct);
    };
    let callback = py.import("types")?.getattr("FunctionType")?.call1((
        direct.getattr("__code__")?,
        factory.get_item(1)?,
        name,
        direct.getattr("__defaults__")?,
        direct.getattr("__closure__")?,
    ))?;
    py.import("functools")?
        .call_method1("update_wrapper", (&callback, &direct))?;
    let bound = factory
        .get_item(0)?
        .call1((&callback, parts.get_item(1)?))?;
    module.setattr(name, &bound)?;
    Ok(bound)
}
