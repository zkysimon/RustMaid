//! Importable service modules for one embedded legacy-plugin worker.
//!
//! Pass the same `shared` dictionary to both dialects of an instance. The
//! caller owns import resolution and listener registration. Nothing here
//! replaces the process-wide SDK modules or constructs another Telegram client.

use std::{fs, path::Path};

use pyo3::{
    exceptions::{PyKeyError, PyValueError},
    prelude::*,
    types::{PyDict, PyList, PyModule},
};

mod attachments;
mod backup_views;
mod cache;
mod commands;
mod config;
mod errors;
mod filters;
mod group;
mod helpers;
mod hooks;
mod injection;
mod managers;
mod messaging;
mod packages;
mod paste;
mod prune;
mod sdk_types;
mod session_files;
mod sign_in;
mod state;
mod subscriptions;
mod telemetry;
mod web_views;
pub use config::set_language;
pub use managers::bind_plugin_settings;
pub use web_views::WebChange;

pub(crate) fn item<'py>(dict: &Bound<'py, PyDict>, key: &str) -> PyResult<Bound<'py, PyAny>> {
    dict.get_item(key)?
        .ok_or_else(|| PyKeyError::new_err(key.to_owned()))
}

pub(crate) fn new_module<'py>(py: Python<'py>, name: &str) -> PyResult<Bound<'py, PyModule>> {
    let module = PyModule::new(py, name)?;
    module.setattr(
        "__package__",
        name.rsplit_once('.').map_or("", |(parent, _)| parent),
    )?;
    Ok(module)
}

pub(crate) fn export(
    module: &Bound<'_, PyModule>,
    source: &Bound<'_, PyAny>,
    names: &[&str],
) -> PyResult<()> {
    for &name in names {
        module.setattr(name, source.getattr(name)?)?;
    }
    Ok(())
}

pub(crate) fn class<'py>(
    py: Python<'py>,
    name: &str,
    base: &Bound<'py, PyAny>,
    attrs: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyAny>> {
    py.import("builtins")?
        .call_method1("type", (name, (base,), attrs))
}

// Preserve annotations on the Python functions that wrap the native callables.
pub(crate) fn annotate(
    function: &Bound<'_, PyAny>,
    parameter: Option<(&str, &Bound<'_, PyAny>)>,
    returns: Option<&Bound<'_, PyAny>>,
) -> PyResult<()> {
    let py = function.py();
    let signature = py
        .import("inspect")?
        .call_method1("signature", (function,))?;
    let annotations = function
        .getattr("__annotations__")?
        .downcast_into::<PyDict>()?
        .copy()?;
    let options = PyDict::new(py);
    if let Some((name, ty)) = parameter {
        annotations.set_item(name, ty)?;
        let parameters = signature.getattr("parameters")?.call_method0("copy")?;
        let arg = parameters.get_item(name)?;
        let hint = PyDict::new(py);
        hint.set_item("annotation", ty)?;
        parameters.set_item(name, arg.call_method("replace", (), Some(&hint))?)?;
        options.set_item("parameters", parameters.call_method0("values")?)?;
    }
    if let Some(ty) = returns {
        annotations.set_item("return", ty)?;
        options.set_item("return_annotation", ty)?;
    }
    function.setattr("__annotations__", annotations)?;
    function.setattr(
        "__signature__",
        signature.call_method("replace", (), Some(&options))?,
    )
}

pub(crate) fn set_annotated_init(
    cls: &Bound<'_, PyAny>,
    glue: &Bound<'_, PyAny>,
    native: &Bound<'_, PyAny>,
    parameter: (&str, &Bound<'_, PyAny>),
) -> PyResult<()> {
    let init = sdk_types::method(glue, native, false)?;
    // annotate reads the wrapped callable's real signature. Keeping it on the
    // descriptor also lets inspect.signature(cls) find it on CPython 3.13.
    annotate(&init, Some(parameter), None)?;
    init.setattr("__name__", "__init__")?;
    init.setattr(
        "__qualname__",
        format!("{}.__init__", cls.getattr("__qualname__")?),
    )?;
    init.setattr("__module__", cls.getattr("__module__")?)?;
    cls.setattr("__init__", init)
}

fn function_exports(
    module: &Bound<'_, PyModule>,
    glue: &Bound<'_, PyAny>,
    names: &[&str],
) -> PyResult<()> {
    // Plugins inspect functions and attach attributes to the helpers they import.
    for &name in names {
        module.setattr(
            name,
            glue.call_method1("function_adapter", (module.getattr(name)?,))?,
        )?;
    }
    Ok(())
}

fn insert_module(modules: &Bound<'_, PyDict>, module: &Bound<'_, PyModule>) -> PyResult<()> {
    modules.set_item(module.name()?, module)
}

/// Build a dictionary keyed by the original Python import paths. Each call
/// gets fresh package containers so the facade can attach plugin-owned
/// decorators. Service objects and shared leaf modules belong to `shared`.
pub fn service_modules(
    py: Python<'_>,
    root: &Path,
    bridge: &Bound<'_, PyAny>,
    dialect: &str,
    shared: &Bound<'_, PyDict>,
) -> PyResult<Py<PyDict>> {
    let modify = match dialect {
        "pyro" => false,
        "modify" => true,
        _ => {
            return Err(PyValueError::new_err(format!(
                "unknown legacy dialect: {dialect}"
            )))
        }
    };
    let bot = bridge.getattr(dialect)?;
    let common = match shared.get_item("_legacy_service_modules")? {
        Some(existing) => existing.downcast_into::<PyDict>()?,
        None => {
            let result = build_shared(py, root, shared)?;
            shared.set_item("_legacy_service_modules", &result)?;
            result
        }
    };
    let modules = common.copy()?;
    let services = new_module(py, "pagermaid.services")?;
    for name in ["client", "scheduler", "sqlite", "logs"] {
        services.setattr(name, item(shared, name)?)?;
    }
    services.setattr("bot", &bot)?;
    services.setattr(
        "Config",
        item(&common, "pagermaid.config")?.getattr("Config")?,
    )?;
    services.add_function(wrap_pyfunction!(get, &services)?)?;
    insert_module(&modules, &services)?;

    let dependence = new_module(py, "pagermaid.dependence")?;
    let sqlite = item(&common, "pagermaid.dependence._sqlite")?;
    export(
        &dependence,
        &sqlite,
        &["sqlite", "get_sudo_list", "status_sudo"],
    )?;
    let request = item(&common, "pagermaid.dependence._request")?;
    export(&dependence, &request, &["headers", "client"])?;
    let scheduler = state::scheduler_module(py, &services, &modules, modify)?;
    export(
        &dependence,
        &scheduler,
        &["scheduler", "add_delete_message_job"],
    )?;
    insert_module(&modules, &scheduler)?;
    insert_module(&modules, &dependence)?;

    let message = sdk_types::add(py, &modules, shared, modify)?;
    injection::install(py, &modules, shared, modify)?;

    let cfg = item(&common, "pagermaid.config")?.getattr("Config")?;
    let version = new_module(py, "pagermaid.version")?;
    version.setattr("pgm_version", "1.5.14")?;
    version.setattr("pgm_version_code", 1514)?;
    version.setattr("pgm_pyrogram", !modify)?;
    version.setattr("pgm_telethon", modify)?;
    insert_module(&modules, &version)?;

    let root_module = new_module(py, "pagermaid")?;
    export(&root_module, &services, &["bot", "scheduler", "logs"])?;
    export(
        &root_module,
        &sqlite,
        &["persistent_vars", "redis", "redis_status"],
    )?;
    export(&root_module, &version, &["pgm_pyrogram", "pgm_telethon"])?;
    root_module.setattr("silent", cfg.getattr("SILENT")?.is_truthy()?)?;
    root_module.setattr(
        "working_dir",
        item(&common, "pagermaid.static")?.getattr("working_dir")?,
    )?;
    // The SDK worker may discover its own user after plugins were imported.
    root_module.setattr("_bridge", bridge)?;
    root_module.add_function(wrap_pyfunction!(root_attr, &root_module)?)?;
    insert_module(&modules, &root_module)?;

    hooks::add_views(py, &modules, &services, modify)?;
    shared.set_item(
        "hooks",
        item(&modules, "pagermaid.hook")?.getattr("HookRunner")?,
    )?;
    helpers::add_views(py, root, &modules, &services, &message, modify)?;

    let bot_module = new_module(py, "pagermaid.services._bot")?;
    bot_module.setattr("bot", &bot)?;
    insert_module(&modules, &bot_module)?;
    for name in ["pagermaid.common", "pagermaid.modules"] {
        if !modules.contains(name)? {
            insert_module(&modules, &new_module(py, name)?)?;
        }
    }
    managers::install(py, root, dialect, &modules, shared)?;
    services.setattr(
        "_command_prefix",
        item(shared, "_management_instance")?.getattr("command_prefix")?,
    )?;
    paste::install(&modules, shared, modify)?;
    commands::install(py, &modules, bridge, modify)?;
    telemetry::install(py, &modules, shared, modify)?;
    web_views::install(py, root, &modules, shared, bridge, modify)?;
    // Wire "import pkg.sub" and "from pkg import sub" to the same modules.
    for (key, module) in modules.iter() {
        let key: String = key.extract()?;
        if let Some((parent, leaf)) = key.rsplit_once('.') {
            let package = item(&modules, parent)?;
            if !package.hasattr("__path__")? {
                package.setattr("__path__", PyList::empty(py))?;
                package.setattr("__package__", parent)?;
            }
            package.setattr(leaf, module)?;
        }
    }
    Ok(modules.unbind())
}

#[pyfunction(pass_module)]
fn get<'py>(module: &Bound<'py, PyModule>, name: &str) -> PyResult<Bound<'py, PyAny>> {
    let attr = match name {
        "Bot" | "Client" | "TelegramClient" => "bot",
        "SqliteDict" => "sqlite",
        "AsyncClient" => "client",
        "AsyncIOScheduler" => "scheduler",
        "Logger" => "logs",
        "Config" => "Config",
        _ => return Ok(module.py().None().into_bound(module.py())),
    };
    module.getattr(attr)
}

#[pyfunction(pass_module, name = "__getattr__")]
fn root_attr<'py>(module: &Bound<'py, PyModule>, name: &str) -> PyResult<Bound<'py, PyAny>> {
    if name == "user_id" {
        let bridge = module.getattr("_bridge")?;
        for client in [module.getattr("bot")?, bridge.getattr("pyro")?] {
            if let Ok(id) = client.getattr("me").and_then(|me| me.getattr("id")) {
                if !id.is_none() {
                    return Ok(id);
                }
            }
        }
        return Ok(0i64.into_pyobject(module.py())?.into_any());
    }
    Err(pyo3::exceptions::PyAttributeError::new_err(name.to_owned()))
}

fn build_shared<'py>(
    py: Python<'py>,
    root: &Path,
    shared: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyDict>> {
    // Serialize first-time Telethon initialization through the same import
    // used to construct a MemorySession. Concurrent first imports of two
    // different child modules can otherwise see a half-built events.common.
    py.import("telethon.sessions")?;
    fs::create_dir_all(root.join("data"))?;
    let modules = PyDict::new(py);
    let config = config::build(py, root)?;
    insert_module(&modules, &config)?;
    let cfg = config.getattr("Config")?;
    let logs = py
        .import("logging")?
        .call_method1("getLogger", ("pagermaid",))?;
    let request = state::http(py)?;
    let scheduler = state::scheduler(py, &cfg)?;
    let storage = state::storage(py, root, &config, &logs)?;
    let static_data = state::static_data(py, root, shared)?;
    let glue = static_data.getattr("_async")?;
    state::schedule_context_cleanup(&static_data, &scheduler)?;
    insert_module(&modules, &errors::install(py, shared, &glue)?)?;
    function_exports(
        &storage,
        &glue,
        &["redis_status", "get_sudo_list", "status_sudo"],
    )?;
    for module in [&request, &storage, &static_data] {
        insert_module(&modules, module)?;
    }
    let httpx = py.import("httpx2")?;
    modules.set_item("httpx", httpx)?;
    let roles = group::module(py, root, &glue, &static_data.getattr("all_permissions")?)?;
    insert_module(&modules, &roles)?;
    let basic = helpers::shared(py, &storage, &config, &logs, &glue)?;
    for module in basic {
        insert_module(&modules, &module)?;
    }
    backup_views::install(py, root, &modules)?;
    shared.set_item("read_context", static_data.getattr("read_context")?)?;
    shared.set_item("hook_functions", static_data.getattr("hook_functions")?)?;
    shared.set_item("scheduler", scheduler)?;
    shared.set_item("sqlite", storage.getattr("sqlite")?)?;
    shared.set_item("client", request.getattr("client")?)?;
    shared.set_item("logs", logs)?;
    Ok(modules)
}

#[cfg(test)]
fn run_embedded_test(exercise: for<'py> fn(Python<'py>) -> PyResult<()>) {
    // These tests configure one interpreter. Concurrent first imports can see
    // collections before CPython 3.13 has registered its collections.abc alias.
    static INTERPRETER: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = INTERPRETER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Python::with_gil(exercise).unwrap();
}
