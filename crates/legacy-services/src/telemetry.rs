//! Legacy telemetry imports for plugins. No reporting hooks are installed.
mod mixpanel;
mod sentry;
mod sponsored;

use pyo3::{prelude::*, types::PyDict};

use crate::{export, insert_module, item, new_module};

const MIX: &str = "pagermaid.modules.mixpanel";
const SENTRY: &str = "pagermaid.modules.sentry";

pub(crate) fn install(
    py: Python<'_>,
    modules: &Bound<'_, PyDict>,
    shared: &Bound<'_, PyDict>,
    modify: bool,
) -> PyResult<()> {
    let [cache, other] = if modify {
        ["_modify_telemetry", "_pyro_telemetry"]
    } else {
        ["_pyro_telemetry", "_modify_telemetry"]
    };
    if let Some(views) = shared.get_item(cache)? {
        modules.call_method1("update", (views,))?;
        return Ok(());
    }
    let previous = shared
        .get_item(other)?
        .map(|v| v.downcast_into::<PyDict>())
        .transpose()?;
    let views = PyDict::new(py);
    let mix = new_module(py, MIX)?;
    let sentry = new_module(py, SENTRY)?;
    for module in [&mix, &sentry] {
        export(module, &item(modules, "pagermaid.config")?, &["Config"])?;
        export(
            module,
            &item(modules, "pagermaid.enums")?,
            &["Client", "Message"],
        )?;
        export(module, &item(modules, "pagermaid.hook")?, &["Hook"])?;
        export(
            module,
            &item(modules, "pagermaid.version")?,
            &["pgm_pyrogram"],
        )?;
        export(module, &item(modules, "pagermaid.static")?, &["_async"])?;
    }
    let services = item(modules, "pagermaid.services")?;
    export(&mix, &services, &["logs", "scheduler"])?;
    mix.setattr("userbot", services.getattr("bot")?)?;
    sponsored::install(&mix, modify)?;
    sentry::sdk_exports(&sentry, modules, modify)?;
    if let Some(previous) = previous {
        mixpanel::share(&mix, &item(&previous, MIX)?)?;
        sentry::share(&sentry, &item(&previous, SENTRY)?)?;
    } else {
        mixpanel::install(&mix)?;
        sentry::install(&sentry)?;
    }
    insert_module(&views, &mix)?;
    insert_module(&views, &sentry)?;
    modules.call_method1("update", (&views,))?;
    shared.set_item(cache, views)
}
