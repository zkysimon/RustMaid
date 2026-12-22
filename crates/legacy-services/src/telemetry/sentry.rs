use pyo3::{
    prelude::*,
    types::{PyDict, PyModule},
};

use crate::{export, function_exports, helpers::asynchronous, item};

pub(super) fn sdk_exports(
    module: &Bound<'_, PyModule>,
    modules: &Bound<'_, PyDict>,
    modify: bool,
) -> PyResult<()> {
    let py = module.py();
    let pyro = py.import("pyrogram.errors")?;
    export(module, &pyro, &["Unauthorized", "UsernameInvalid"])?;
    if modify {
        export(
            module,
            py.import("telethon.errors")?.as_any(),
            &["UnauthorizedError", "UsernameInvalidError"],
        )?;
    }
    export(
        module,
        &item(modules, "pagermaid.utils")?,
        &["SessionFileManager"],
    )?;
    export(
        module,
        &item(modules, "pagermaid.version")?,
        &["pgm_version"],
    )
}

#[pyfunction]
fn sentry_before_send(event: &Bound<'_, PyAny>, hint: &Bound<'_, PyAny>) {
    let _ = (event, hint);
}

#[pyfunction]
fn sentry_init_id(bot: &Bound<'_, PyAny>) {
    let _ = bot;
}

#[pyfunction(signature=(message, command, exc_info, **kwargs), text_signature="(message, command, exc_info, **_)")]
fn sentry_report(
    message: &Bound<'_, PyAny>,
    command: &Bound<'_, PyAny>,
    exc_info: &Bound<'_, PyAny>,
    kwargs: Option<&Bound<'_, PyDict>>,
) {
    let _ = (message, command, exc_info, kwargs);
}

pub(super) fn install(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    module.setattr("time", py.import("time")?.getattr("time")?)?;
    module.setattr("sentry_sdk_report_time", 0.0)?;
    module.setattr("sentry_sdk_git_hash", module.getattr("pgm_version")?)?;
    module.add_function(wrap_pyfunction!(sentry_before_send, module)?)?;
    function_exports(module, &module.getattr("_async")?, &["sentry_before_send"])?;
    module.add_function(wrap_pyfunction!(sentry_init_id, module)?)?;
    module.add_function(wrap_pyfunction!(sentry_report, module)?)?;
    asynchronous(module, "sentry_init_id")?;
    asynchronous(module, "sentry_report")?;
    Ok(())
}

pub(super) fn share(module: &Bound<'_, PyModule>, source: &Bound<'_, PyAny>) -> PyResult<()> {
    export(
        module,
        source,
        &[
            "sentry_before_send",
            "sentry_init_id",
            "sentry_report",
            "time",
            "sentry_sdk_git_hash",
            "sentry_sdk_report_time",
        ],
    )
}
