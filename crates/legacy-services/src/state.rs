use std::path::Path;

use pyo3::{
    exceptions::PyModuleNotFoundError,
    prelude::*,
    types::{PyDict, PyList, PyModule, PySet},
};

use crate::{item, new_module};

pub(crate) const PHASES: &[&str] = &[
    "startup",
    "shutdown",
    "command_pre",
    "command_post",
    "process_error",
    "load_plugins_finished",
    "reload_pre",
];

pub(crate) fn static_data<'py>(
    py: Python<'py>,
    root: &Path,
    shared: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyModule>> {
    let module = new_module(py, "pagermaid.static")?;
    module.setattr(
        "working_dir",
        py.import("os")?.call_method1("fspath", (root,))?,
    )?;
    for name in ["read_context", "help_messages"] {
        let storage = shared
            .get_item(name)?
            .unwrap_or_else(|| PyDict::new(py).into_any());
        module.setattr(name, storage)?;
    }
    module.setattr("_context_lock", py.import("asyncio")?.call_method0("Lock")?)?;
    module.setattr("_context_owners", PyDict::new(py))?;
    module.setattr("all_permissions", PyList::empty(py))?;
    let phases = PyDict::new(py);
    for phase in PHASES {
        phases.set_item(*phase, PySet::empty(py)?)?;
    }
    module.setattr("hook_functions", phases)?;
    let dt = py.import("datetime")?;
    module.setattr(
        "start_time",
        dt.getattr("datetime")?
            .call_method1("now", (dt.getattr("timezone")?.getattr("utc")?,))?,
    )?;
    let glue = new_module(py, "_pagermaid_legacy_service_async")?;
    py.run(
        pyo3::ffi::c_str!(include_str!("../../../compat/python/async_bridge.py")),
        Some(&glue.dict()),
        None,
    )?;
    module.setattr("_async", glue)?;
    Ok(module)
}

#[pyfunction(pass_module)]
fn clear_unclaimed(module: &Bound<'_, PyModule>, _value: &Bound<'_, PyAny>) -> PyResult<()> {
    let contexts = module.getattr("read_context")?.downcast_into::<PyDict>()?;
    let owners = module
        .getattr("_context_owners")?
        .downcast_into::<PyDict>()?;
    for key in contexts.keys() {
        if !owners.contains(&key)? {
            contexts.del_item(key)?;
        }
    }
    Ok(())
}

#[pyfunction(pass_module)]
fn clear_read_context_cron<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let options = PyDict::new(py);
    options.set_item("context", module.getattr("_context_lock")?)?;
    module.getattr("_async")?.call_method(
        "then",
        (py.None(), wrap_pyfunction!(clear_unclaimed, module)?),
        Some(&options),
    )
}

/// Register once per worker, alongside its one scheduler and shared ownership table.
pub(crate) fn schedule_context_cleanup(
    module: &Bound<'_, PyModule>,
    scheduler: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let py = module.py();
    let cleanup = module.getattr("_async")?.call_method1(
        "coroutine",
        (wrap_pyfunction!(clear_read_context_cron, module)?,),
    )?;
    cleanup.setattr("__module__", "pagermaid.modules.reload")?;
    let options = PyDict::new(py);
    options.set_item("id", "reload.clear_read_context")?;
    options.set_item("hour", 4)?;
    options.set_item("replace_existing", true)?;
    scheduler.call_method("add_job", (&cleanup, "cron"), Some(&options))?;
    module.setattr("_clear_read_context", cleanup)
}

pub(crate) fn http<'py>(py: Python<'py>) -> PyResult<Bound<'py, PyModule>> {
    let module = new_module(py, "pagermaid.dependence._request")?;
    let headers = PyDict::new(py);
    headers.set_item("user-agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/102.0.5005.72 Safari/537.36")?;
    let kwargs = PyDict::new(py);
    kwargs.set_item("headers", &headers)?;
    kwargs.set_item("timeout", 10.0)?;
    let httpx = py.import("httpx2")?;
    module.setattr(
        "client",
        httpx.getattr("AsyncClient")?.call((), Some(&kwargs))?,
    )?;
    module.setattr("headers", headers)?;
    module.setattr("httpx2", httpx)?;
    Ok(module)
}

fn redis<'py>(
    py: Python<'py>,
    config: &Bound<'py, PyModule>,
    logs: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let raw = config.getattr("config")?.downcast_into::<PyDict>()?;
    let Some(settings) = raw.get_item("redis")?.filter(|v| !v.is_none()) else {
        return Ok(py.None().into_bound(py));
    };
    let settings = settings.downcast_into::<PyDict>()?;
    let package = match py.import("redis") {
        Ok(module) => module,
        Err(err)
            if err.is_instance_of::<PyModuleNotFoundError>(py)
                && err
                    .value(py)
                    .getattr("name")?
                    .extract::<Option<String>>()?
                    .as_deref()
                    == Some("redis") =>
        {
            logs.call_method1("warning", ("Legacy Redis is configured but redis-py is missing. Install requirements-legacy-redis.txt.",))?;
            return Ok(py.None().into_bound(py));
        }
        Err(err) => return Err(err),
    };
    let kwargs = PyDict::new(py);
    kwargs.set_item("host", settings.call_method1("get", ("host", "localhost"))?)?;
    kwargs.set_item("port", settings.call_method1("get", ("port", 6379))?)?;
    kwargs.set_item("db", settings.call_method1("get", ("db", 14))?)?;
    kwargs.set_item("password", settings.call_method1("get", ("password", ""))?)?;
    kwargs.set_item("protocol", 2)?;
    kwargs.set_item("decode_responses", false)?;
    let backoff = py.import("redis.backoff")?.call_method0("NoBackoff")?;
    kwargs.set_item(
        "retry",
        py.import("redis.retry")?
            .call_method1("Retry", (backoff, 0))?,
    )?;
    package.getattr("StrictRedis")?.call((), Some(&kwargs))
}

#[pyfunction(pass_module)]
fn redis_status(module: &Bound<'_, PyModule>) -> PyResult<bool> {
    let redis = module.getattr("redis")?;
    if redis.is_none() {
        return Ok(false);
    }
    match redis.call_method0("ping") {
        Ok(value) => value.is_truthy(),
        Err(error) if error.is_instance_of::<pyo3::exceptions::PyException>(module.py()) => {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

#[pyfunction(pass_module)]
fn get_sudo_list<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    module
        .getattr("sqlite")?
        .call_method1("get", ("sudo_list", PyList::empty(module.py())))
}

#[pyfunction(pass_module)]
fn status_sudo<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    module
        .getattr("sqlite")?
        .call_method1("get", ("sudo_enable", false))
}

pub(crate) fn storage<'py>(
    py: Python<'py>,
    root: &Path,
    config: &Bound<'py, PyModule>,
    logs: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyModule>> {
    let module = new_module(py, "pagermaid.dependence._sqlite")?;
    module.setattr("redis", redis(py, config, logs)?)?;
    module.setattr("persistent_vars", PyDict::new(py))?;
    let path = root.join("data/data.sqlite");
    let kwargs = PyDict::new(py);
    kwargs.set_item("autocommit", true)?;
    if path.is_file() {
        // An existing WAL database may already be open in the Rust process.
        // SqliteDict otherwise tries to switch it back to DELETE on every open.
        let reader = py.import("sqlite3")?.call_method1("connect", (&path,))?;
        let row = reader
            .call_method1("execute", ("PRAGMA journal_mode",))
            .and_then(|cursor| cursor.call_method0("fetchone"));
        let closed = reader.call_method0("close");
        let mode: String = row?.get_item(0)?.extract()?;
        closed?;
        kwargs.set_item("journal_mode", mode)?;
    }
    let class = py.import("sqlitedict")?.getattr("SqliteDict")?;
    let path = py.import("pathlib")?.call_method1("Path", (path,))?;
    let db = class.call((&path,), Some(&kwargs))?;
    // sqlitedict 2.1 opens its private connection with synchronous=OFF.
    db.getattr("conn")?
        .call_method1("select_one", ("PRAGMA synchronous=FULL",))?;
    module.setattr("sqlite", db)?;
    module.setattr("SqliteDict", class)?;
    module.setattr("sqlite_path", path)?;
    module.add_function(wrap_pyfunction!(get_sudo_list, &module)?)?;
    module.add_function(wrap_pyfunction!(status_sudo, &module)?)?;
    module.add_function(wrap_pyfunction!(redis_status, &module)?)?;
    Ok(module)
}

pub(crate) fn scheduler<'py>(
    py: Python<'py>,
    cfg: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let tz = py
        .import("pytz")?
        .call_method1("timezone", (cfg.getattr("TIME_ZONE")?,))?;
    let kwargs = PyDict::new(py);
    kwargs.set_item("timezone", tz)?;
    py.import("apscheduler.schedulers.asyncio")?
        .getattr("AsyncIOScheduler")?
        .call((), Some(&kwargs))
}

#[pyfunction(pass_module, signature=(message, delete_seconds=60.0), text_signature="(message, delete_seconds=60)")]
fn add_delete_message_job(
    module: &Bound<'_, PyModule>,
    message: &Bound<'_, PyAny>,
    delete_seconds: f64,
) -> PyResult<()> {
    let py = module.py();
    let scheduler = module.getattr("scheduler")?;
    let chat = if module.getattr("pgm_pyrogram")?.is_truthy()? {
        message.getattr("chat")?.getattr("id")?
    } else {
        message.getattr("chat_id")?
    };
    let job = format!(
        "{}|{}|delete_message",
        chat.str()?,
        message.getattr("id")?.str()?
    );
    let dt = py.import("datetime")?;
    let now = dt
        .getattr("datetime")?
        .call_method1("now", (scheduler.getattr("timezone")?,))?;
    let delay = PyDict::new(py);
    delay.set_item("seconds", delete_seconds)?;
    let run_date = now.call_method1(
        "__add__",
        (dt.getattr("timedelta")?.call((), Some(&delay))?,),
    )?;
    let kwargs = PyDict::new(py);
    kwargs.set_item("id", &job)?;
    kwargs.set_item("name", job)?;
    kwargs.set_item("args", PyList::new(py, [message])?)?;
    kwargs.set_item("run_date", run_date)?;
    kwargs.set_item("replace_existing", true)?;
    scheduler.call_method(
        "add_job",
        (module.getattr("delete_message")?, "date"),
        Some(&kwargs),
    )?;
    Ok(())
}

pub(crate) fn scheduler_module<'py>(
    py: Python<'py>,
    services: &Bound<'py, PyModule>,
    modules: &Bound<'py, PyDict>,
    modify: bool,
) -> PyResult<Bound<'py, PyModule>> {
    let module = new_module(py, "pagermaid.dependence._scheduler")?;
    let scheduler = services.getattr("scheduler")?;
    module.setattr("AsyncIOScheduler", scheduler.get_type())?;
    module.setattr("scheduler", scheduler)?;
    module.setattr("pgm_pyrogram", !modify)?;
    module.setattr(
        "delete_message",
        item(modules, "pagermaid.static")?
            .getattr("_async")?
            .getattr("delete_message")?,
    )?;
    module.add_function(wrap_pyfunction!(add_delete_message_job, &module)?)?;
    crate::function_exports(
        &module,
        &item(modules, "pagermaid.static")?.getattr("_async")?,
        &["add_delete_message_job"],
    )?;
    Ok(module)
}
