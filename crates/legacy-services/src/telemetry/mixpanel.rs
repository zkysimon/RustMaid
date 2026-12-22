mod client;

use pyo3::{
    prelude::*,
    types::{PyDict, PyInt, PyModule},
};

use super::{command_name, enabled, register, sender, with_me};
use crate::{export, helpers::asynchronous, messaging::optional};

fn allowed(module: &Bound<'_, PyModule>, instance: &Bound<'_, PyAny>) -> PyResult<bool> {
    Ok(enabled(module, "ALLOW_ANALYTIC", "MIXPANEL_API")?
        && instance
            .getattr("_token")?
            .eq(module.getattr("_credential")?)?)
}

#[pyfunction(pass_module)]
fn schedule_profile(
    module: &Bound<'_, PyModule>,
    bot: &Bound<'_, PyAny>,
    force_update: bool,
    me: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let data = PyDict::new(module.py());
    data.set_item("$first_name", me.getattr("first_name")?)?;
    let premium = me.getattr(if me.hasattr("is_premium")? {
        "is_premium"
    } else {
        "premium"
    })?;
    data.set_item("is_premium", premium)?;
    if let Some(username) = optional(me, "username")? {
        if username.is_truthy()? {
            data.set_item("username", username)?;
        }
    }
    let options = PyDict::new(module.py());
    options.set_item("force_update", force_update)?;
    let pending = module.getattr("mp")?.call_method(
        "people_set",
        (me.getattr("id")?.str()?, data),
        Some(&options),
    )?;
    bot.getattr("loop")?
        .call_method1("create_task", (pending,))?;
    Ok(())
}

#[pyfunction(pass_module, signature=(bot, force_update=false))]
fn set_people<'py>(
    module: &Bound<'py, PyModule>,
    bot: &Bound<'py, PyAny>,
    force_update: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let mp = module.getattr("mp")?;
    if !enabled(module, "ALLOW_ANALYTIC", "MIXPANEL_API")?
        || (!force_update && mp.getattr("is_people_set")?.is_truthy()?)
    {
        return Ok(py.None().into_bound(py));
    }
    let callback = py.import("functools")?.call_method1(
        "partial",
        (
            wrap_pyfunction!(schedule_profile, module)?,
            bot,
            force_update,
        ),
    )?;
    with_me(module, bot, &callback)
}

#[pyfunction(pass_module)]
fn mixpanel_init_id<'py>(
    module: &Bound<'py, PyModule>,
    bot: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    module.call_method1("set_people", (bot,))
}

#[pyfunction(pass_module)]
fn schedule_event(
    module: &Bound<'_, PyModule>,
    bot: &Bound<'_, PyAny>,
    message: &Bound<'_, PyAny>,
    command: &str,
    sub_command: &Bound<'_, PyAny>,
    me: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let mut sender_id = sender(message)?;
    let own_id = me.getattr("id")?;
    if sender_id.is_instance_of::<PyInt>() && sender_id.lt(0)? {
        let outgoing = if message.hasattr("outgoing")? {
            message.getattr("outgoing")?
        } else {
            message.getattr("out")?
        };
        if outgoing.is_truthy()? {
            sender_id = own_id.clone();
        }
    }
    // command and sub_command are registered names from the router. Never
    // consult message text, captions, parameters or the current session.
    let properties = PyDict::new(module.py());
    properties.set_item("command", command)?;
    properties.set_item("bot_id", own_id)?;
    if !sub_command.is_none() {
        properties.set_item("sub_command", sub_command)?;
    }
    let pending = module.getattr("mp")?.call_method1(
        "track",
        (sender_id.str()?, format!("Function {command}"), properties),
    )?;
    bot.getattr("loop")?
        .call_method1("create_task", (pending,))?;
    Ok(())
}

#[pyfunction(pass_module)]
fn after_profile<'py>(
    module: &Bound<'py, PyModule>,
    bot: &Bound<'py, PyAny>,
    callback: &Bound<'py, PyAny>,
    _result: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    with_me(module, bot, callback)
}

#[pyfunction(pass_module)]
fn mixpanel_report<'py>(
    module: &Bound<'py, PyModule>,
    bot: &Bound<'py, PyAny>,
    message: &Bound<'py, PyAny>,
    command: &Bound<'py, PyAny>,
    sub_command: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    if !enabled(module, "ALLOW_ANALYTIC", "MIXPANEL_API")? {
        return Ok(py.None().into_bound(py));
    }
    let Some(name) = command_name(command) else {
        return Ok(py.None().into_bound(py));
    };
    let partial = py.import("functools")?.getattr("partial")?;
    let event = partial.call1((
        wrap_pyfunction!(schedule_event, module)?,
        bot,
        message,
        name,
        command_name(sub_command),
    ))?;
    let after = partial.call1((wrap_pyfunction!(after_profile, module)?, bot, event))?;
    module
        .getattr("_async")?
        .call_method1("then", (module.call_method1("set_people", (bot,))?, after))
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
    if enabled(module, "ALLOW_ANALYTIC", "MIXPANEL_API")? {
        register(module, "on_startup", "mixpanel_init_id")?;
        register(module, "command_postprocessor", "mixpanel_report")?;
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
