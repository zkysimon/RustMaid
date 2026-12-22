//! Optional telemetry for an instance of the compatibility worker.
mod mixpanel;
mod sentry;
mod sponsored;

use std::path::PathBuf;

use pyo3::{
    prelude::*,
    types::{PyDict, PyModule},
};

use crate::{export, insert_module, item, messaging::optional, new_module};

const MIX: &str = "pagermaid.modules.mixpanel";
const SENTRY: &str = "pagermaid.modules.sentry";

// Config exposes the historical fallback credentials and default-true flags to
// plugins. Neither is evidence that the owner configured telemetry.
fn configured<'py>(
    config: &Bound<'py, PyAny>,
    flag: (&str, &str),
    credential: (&str, &str),
) -> PyResult<Option<String>> {
    let py = config.py();
    let root: PathBuf = config.getattr("DATA_PATH")?.extract()?;
    let raw = if root.join("config.yml").is_file() || root.with_file_name("config.yml").is_file() {
        config.getattr("config")?.downcast_into::<PyDict>()?
    } else {
        // In the absence of a file, config.config is a copy of config.gen.yml.
        PyDict::new(py)
    };
    let env = py.import("os")?.getattr("environ")?;
    let setting =
        |(key, var): (&str, &str)| env.call_method1("get", (var, raw.call_method1("get", (key,))?));
    if !config
        .call_method1("strtobool", (setting(flag)?, false))?
        .is_truthy()?
    {
        return Ok(None);
    }
    Ok(setting(credential)?
        .extract::<String>()
        .ok()
        .filter(|s| !s.trim().is_empty()))
}

fn enabled(module: &Bound<'_, PyModule>, flag: &str, key: &str) -> PyResult<bool> {
    let configured = module.getattr("_credential")?;
    let config = module.getattr("Config")?;
    Ok(!configured.is_none()
        && config.getattr(flag)?.is_truthy()?
        && configured.eq(config.getattr(key)?)?)
}

fn register(module: &Bound<'_, PyModule>, hook: &str, callback: &str) -> PyResult<()> {
    module
        .getattr("Hook")?
        .call_method0(hook)?
        .call1((module.getattr(callback)?,))?;
    Ok(())
}

#[pyfunction]
fn remember_me<'py>(
    bot: &Bound<'py, PyAny>,
    callback: &Bound<'py, PyAny>,
    me: Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    bot.setattr("me", &me)?;
    callback.call1((me,))
}

fn with_me<'py>(
    module: &Bound<'py, PyModule>,
    bot: &Bound<'py, PyAny>,
    callback: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if let Some(me) = optional(bot, "me")? {
        if me.is_truthy()? {
            return callback.call1((me,));
        }
    }
    let remember = module.py().import("functools")?.call_method1(
        "partial",
        (wrap_pyfunction!(remember_me, module)?, bot, callback),
    )?;
    module
        .getattr("_async")?
        .call_method1("then", (bot.call_method0("get_me")?, remember))
}

// The hook runner is shared. A callback can receive the other dialect's event.
fn sender<'py>(message: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    if message.hasattr("sender_chat")? || message.hasattr("from_user")? {
        let sender = match optional(message, "sender_chat")? {
            Some(chat) => Some(chat),
            None => optional(message, "from_user")?,
        };
        match sender {
            Some(peer) => peer.getattr("id"),
            None => Ok("".into_pyobject(message.py())?.into_any()),
        }
    } else {
        message.getattr("sender_id")
    }
}

fn command_name(value: &Bound<'_, PyAny>) -> Option<String> {
    // A registered command label is useful for diagnostics. A command line can
    // include a password or the text of a message.
    value.extract::<String>().ok().filter(|s| {
        !s.is_empty()
            && s.len() <= 128
            && s.chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
    })
}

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
    let config = item(modules, "pagermaid.config")?;
    let mix = new_module(py, MIX)?;
    let sentry = new_module(py, SENTRY)?;
    for module in [&mix, &sentry] {
        export(module, &config, &["Config"])?;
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
    mix.setattr("request", services.getattr("client")?)?;
    sponsored::install(&mix, modify)?;
    sentry::sdk_exports(&sentry, modules, modify)?;
    if let Some(previous) = previous {
        // Modify delegates the implementation to the common module. Share the
        // profile flag, optional Sentry client and hooks across all plugin scopes.
        mixpanel::share(&mix, &item(&previous, MIX)?)?;
        sentry::share(&sentry, &item(&previous, SENTRY)?)?;
    } else {
        mix.setattr(
            "_credential",
            configured(
                &config,
                ("allow_analytic", "PGM_ALLOW_ANALYTIC"),
                ("mixpanel_api", "MIXPANEL_API"),
            )?,
        )?;
        sentry.setattr(
            "_credential",
            configured(
                &config,
                ("error_report", "PGM_ERROR_REPORT"),
                ("sentry_api", "SENTRY_API"),
            )?,
        )?;
        mixpanel::install(&mix)?;
        sentry::install(&sentry)?;
    }
    insert_module(&views, &mix)?;
    insert_module(&views, &sentry)?;
    modules.call_method1("update", (&views,))?;
    shared.set_item(cache, views)
}
