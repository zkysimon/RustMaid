mod client;

use pyo3::{prelude::*, types::PyModule};

use crate::{export, helpers::asynchronous};

#[pyfunction(signature=(bot, force_update=false))]
fn set_people(bot: &Bound<'_, PyAny>, force_update: bool) {
    let _ = (bot, force_update);
}

#[pyfunction]
fn mixpanel_init_id(bot: &Bound<'_, PyAny>) {
    let _ = bot;
}

#[pyfunction]
fn mixpanel_report(
    bot: &Bound<'_, PyAny>,
    message: &Bound<'_, PyAny>,
    command: &Bound<'_, PyAny>,
    sub_command: &Bound<'_, PyAny>,
) {
    let _ = (bot, message, command, sub_command);
}

pub(super) fn install(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    for name in ["json", "datetime", "time", "uuid", "contextlib"] {
        module.setattr(name, py.import(name)?)?;
    }
    module.setattr("Union", py.import("typing")?.getattr("Union")?)?;
    client::install(module)?;
    module.add_function(wrap_pyfunction!(set_people, module)?)?;
    module.add_function(wrap_pyfunction!(mixpanel_init_id, module)?)?;
    module.add_function(wrap_pyfunction!(mixpanel_report, module)?)?;
    for name in ["set_people", "mixpanel_init_id", "mixpanel_report"] {
        asynchronous(module, name)?;
    }
    Ok(())
}

pub(super) fn share(module: &Bound<'_, PyModule>, source: &Bound<'_, PyAny>) -> PyResult<()> {
    export(
        module,
        source,
        &[
            "json",
            "datetime",
            "time",
            "uuid",
            "contextlib",
            "Union",
            "Mixpanel",
            "DatetimeSerializer",
            "mp",
            "set_people",
            "mixpanel_init_id",
            "mixpanel_report",
        ],
    )
}
