//! Historical read helpers. Keep the native SDK reply and timezone types.
use super::view;
use crate::{function_exports, helpers::asynchronous, item};
use pyo3::{
    prelude::*,
    types::{PyDict, PyModule},
};
use sysinfo::System;

#[pyfunction]
fn get_timezone<'py>(py: Python<'py>, target: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    if !target.is_truthy()? {
        return Ok(py.None().into_bound(py));
    }
    let pytz = py.import("pytz")?;
    let countries = pytz.getattr("country_names")?;
    let mut code = target.call_method0("upper")?;
    if !countries.contains(&code)? {
        let wanted = target.call_method0("casefold")?;
        code = py.None().into_bound(py);
        for pair in countries.call_method0("items")?.try_iter()? {
            let pair = pair?;
            if pair.get_item(1)?.call_method0("casefold")?.eq(&wanted)? {
                code = pair.get_item(0)?;
                break;
            }
        }
    }
    if code.is_none() {
        return Ok(code);
    }
    let zones = pytz
        .getattr("country_timezones")?
        .call_method1("get", (code,))?;
    if zones.is_truthy()? {
        pytz.call_method1("timezone", (zones.get_item(0)?,))
    } else {
        Ok(py.None().into_bound(py))
    }
}

#[pyfunction(name = "from_msg_get_sudo_id")]
fn pyro_sudo_id<'py>(message: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let reply = message.getattr("reply_to_message")?;
    if reply.is_none() {
        return message.getattr("chat")?.getattr("id");
    }
    let user = reply.getattr("from_user")?;
    if user.is_none() {
        reply.getattr("sender_chat")?.getattr("id")
    } else {
        user.getattr("id")
    }
}

#[pyfunction]
fn reply_sender<'py>(
    message: &Bound<'py, PyAny>,
    reply: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if reply.is_none() {
        message.getattr("chat_id")
    } else {
        reply.getattr("sender_id")
    }
}

#[pyfunction(pass_module, name = "from_msg_get_sudo_id")]
fn modify_sudo_id<'py>(
    module: &Bound<'py, PyModule>,
    message: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if !message.getattr("reply_to_msg_id")?.is_truthy()? {
        return message.getattr("chat_id");
    }
    let py = module.py();
    let choose = py
        .import("functools")?
        .call_method1("partial", (wrap_pyfunction!(reply_sender, py)?, message))?;
    module
        .getattr("_async")?
        .call_method1("then", (message.call_method0("get_reply_message")?, choose))
}

#[pyfunction(signature=(num, suffix="B"))]
fn readable(mut num: f64, suffix: &str) -> String {
    for unit in ["", "Ki", "Mi", "Gi", "Ti", "Pi", "Ei", "Zi"] {
        if num.abs() < 1024.0 {
            return format!("{num:3.1}{unit}{suffix}");
        }
        num /= 1024.0;
    }
    format!("{num:.1}Yi{suffix}")
}

#[pyfunction]
fn get_uptime() -> String {
    let mut seconds = System::uptime();
    let mut parts = Vec::new();
    for (unit, factor) in [
        ("day", 86400),
        ("hour", 3600),
        ("minute", 60),
        ("second", 1),
    ] {
        let count = seconds / factor;
        seconds %= factor;
        if count != 0 || !parts.is_empty() || unit == "second" {
            let plural = if count == 1 { "" } else { "s" };
            parts.push(format!("{count} {unit}{plural}"));
        }
    }
    let last = parts.pop().unwrap_or_default();
    if parts.is_empty() {
        last
    } else {
        format!("{} and {last}", parts.join(", "))
    }
}

#[pyfunction]
fn get_ram(py: Python<'_>) -> PyResult<String> {
    let mut system = System::new();
    system.refresh_memory();
    let (total, used) = (system.total_memory(), system.used_memory());
    if total == 0 {
        return Err(pyo3::exceptions::PyRuntimeError::new_err(
            "system memory information is unavailable",
        ));
    }
    let percent = py
        .import("builtins")?
        .call_method1("round", (100.0 * used as f64 / total as f64, 2))?;
    Ok(format!(
        "{} / {} ({}%)",
        readable(used as f64, "B"),
        readable(total as f64, "B"),
        percent.str()?
    ))
}

// The parent owns the application version and lifetime. Keep the historical
// Status instance and the compatibility worker's real system/process samples.
#[pyfunction]
fn status_fields<'py>(version: &str, samples: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let record = samples.get_item(1)?;
    record.setattr("version", version)?;
    record.setattr("run_time", samples.get_item(0)?)?;
    Ok(record)
}

#[pyfunction(pass_module)]
fn status_sample<'py>(
    module: &Bound<'py, PyModule>,
    snapshot: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let version: String = snapshot.get_item("version")?.extract()?;
    let seconds: u64 = snapshot
        .get_item("health")?
        .get_item("uptime_seconds")?
        .extract()?;
    let common = module.getattr("_common_status")?;
    let uptime = common.call_method1("human_time_duration", (seconds,))?;
    let sample = common.call_method0("get_status")?;
    let results = py
        .import("asyncio")?
        .call_method1("gather", (uptime, sample))?;
    let finish = py
        .import("functools")?
        .call_method1("partial", (wrap_pyfunction!(status_fields, py)?, version))?;
    module
        .getattr("_async")?
        .call_method1("then", (results, finish))
}

#[pyfunction(pass_module)]
fn get_status<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    let query = module
        .getattr("_bridge")?
        .getattr("wire")?
        .call_method1("framework", ("query", "status", PyDict::new(module.py())))?;
    module
        .getattr("_async")?
        .call_method1("then", (query, wrap_pyfunction!(status_sample, module)?))
}

pub(super) fn install(
    py: Python<'_>,
    modules: &Bound<'_, PyDict>,
    glue: &Bound<'_, PyAny>,
    modify: bool,
) -> PyResult<()> {
    let state = item(modules, "pagermaid.static")?;
    let reload = view(py, modules, "reload")?;
    reload.setattr(
        "clear_read_context_cron",
        state.getattr("_clear_read_context")?,
    )?;
    reload.setattr("read_context", state.getattr("read_context")?)?;
    let clock = view(py, modules, "clock")?;
    clock.setattr("_async", glue)?;
    clock.add_function(wrap_pyfunction!(get_timezone, &clock)?)?;
    asynchronous(&clock, "get_timezone")?;

    let sudo = view(py, modules, "sudo")?;
    if modify {
        sudo.setattr("_async", glue)?;
        sudo.add_function(wrap_pyfunction!(modify_sudo_id, &sudo)?)?;
        asynchronous(&sudo, "from_msg_get_sudo_id")?;
    } else {
        sudo.add_function(wrap_pyfunction!(pyro_sudo_id, &sudo)?)?;
        function_exports(&sudo, glue, &["from_msg_get_sudo_id"])?;
    }

    let status = view(py, modules, "status")?;
    status.add_function(wrap_pyfunction!(readable, &status)?)?;
    status.add_function(wrap_pyfunction!(get_uptime, &status)?)?;
    status.add_function(wrap_pyfunction!(get_ram, &status)?)?;
    function_exports(&status, glue, &["readable", "get_uptime", "get_ram"])?;
    status.setattr("_async", glue)?;
    status.setattr("_common_status", item(modules, "pagermaid.common.status")?)?;
    status.setattr("_bridge", item(modules, "pagermaid")?.getattr("_bridge")?)?;
    status.add_function(wrap_pyfunction!(get_status, &status)?)?;
    asynchronous(&status, "get_status")?;
    Ok(())
}
