//! The archived dme plugin calls self_prune.handler(message) directly.
//! Expose that callable without registering a second selfprune command.

use pyo3::{
    prelude::*,
    types::{PyDict, PyModule},
};

use crate::{export, helpers::asynchronous, insert_module, new_module};

#[pyfunction]
fn in_range(low: i64, high: i64, message: &Bound<'_, PyAny>) -> PyResult<bool> {
    let id: i64 = message.getattr("id")?.extract()?;
    Ok(low < id && id <= high)
}

fn notification<'py>(
    module: &Bound<'py, PyModule>,
    client: &Bound<'py, PyAny>,
    chat: &Bound<'py, PyAny>,
    thread: Option<i64>,
    removed: &str,
    count: &str,
) -> PyResult<Bound<'py, PyAny>> {
    let lang = |key: &str| module.call_method1("lang", (key,))?.extract::<String>();
    let text = format!(
        "{} {removed} / {count} {}",
        lang("spn_deleted")?,
        lang("prune_hint2")?
    );
    let options = PyDict::new(module.py());
    if !module.getattr("_modify")?.is_truthy()? {
        options.set_item("message_thread_id", thread)?;
    }
    client.call_method("send_message", (chat, text), Some(&options))
}

#[pyfunction(pass_module, name = "send_prune_notify")]
fn pyro_notice<'py>(
    module: &Bound<'py, PyModule>,
    bot: &Bound<'py, PyAny>,
    message: &Bound<'py, PyAny>,
    count_buffer: &Bound<'py, PyAny>,
    count: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    notification(
        module,
        bot,
        &message.getattr("chat")?.getattr("id")?,
        message.getattr("message_thread_id")?.extract()?,
        count_buffer.str()?.to_str()?,
        count.str()?.to_str()?,
    )
}
#[pyfunction(pass_module, name = "send_prune_notify")]
fn modify_notice<'py>(
    module: &Bound<'py, PyModule>,
    context: &Bound<'py, PyAny>,
    count_buffer: &Bound<'py, PyAny>,
    count: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    notification(
        module,
        &context.getattr("client")?,
        &context.getattr("chat_id")?,
        None,
        count_buffer.str()?.to_str()?,
        count.str()?.to_str()?,
    )
}

#[pyfunction(pass_module)]
fn report<'py>(
    module: &Bound<'py, PyModule>,
    client: &Bound<'py, PyAny>,
    chat: &Bound<'py, PyAny>,
    thread: Option<i64>,
    count: u64,
    removed: u64,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let notice = notification(
        module,
        client,
        chat,
        thread,
        &removed.to_string(),
        &count.to_string(),
    )?;
    let glue = module.getattr("_async")?;
    let options = PyDict::new(py);
    options.set_item("delay", 1)?;
    let delete = py
        .import("functools")?
        .getattr("partial")?
        .call((glue.getattr("delayed_delete")?,), Some(&options))?;
    glue.call_method1("then", (notice, delete))
}

#[pyfunction(pass_module)]
fn history<'py>(
    module: &Bound<'py, PyModule>,
    client: &Bound<'py, PyAny>,
    message: &Bound<'py, PyAny>,
    low: i64,
    high: i64,
    count: u64,
    _deleted: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let modify = module.getattr("_modify")?.is_truthy()?;
    let chat = if modify {
        message.getattr("chat_id")?
    } else {
        message.getattr("chat")?.getattr("id")?
    };
    let options = PyDict::new(py);
    options.set_item("from_user", "me")?;
    options.set_item("min_id", low)?;
    let stream = if modify {
        options.set_item("max_id", i128::from(high) + 1)?;
        client.call_method("iter_messages", (&chat,), Some(&options))?
    } else {
        client.call_method("search_messages", (&chat,), Some(&options))?
    };
    let partial = py.import("functools")?.getattr("partial")?;
    let predicate = partial.call1((wrap_pyfunction!(in_range, py)?, low, high))?;
    let glue = module.getattr("_async")?;
    let removed = glue.call_method1("prune_messages", (client, &chat, stream, predicate, count))?;
    let thread = if modify {
        None
    } else {
        message
            .getattr("message_thread_id")?
            .extract::<Option<i64>>()?
    };
    let done = partial.call1((
        wrap_pyfunction!(report, module)?,
        client,
        chat,
        thread,
        count,
    ))?;
    glue.call_method1("then", (removed, done))
}

fn run_self_prune<'py>(
    module: &Bound<'py, PyModule>,
    bot: Option<&Bound<'py, PyAny>>,
    message: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let modify = module.getattr("_modify")?.is_truthy()?;
    let parameters = message.getattr("parameter")?;
    let invalid = || message.call_method1("edit", (module.call_method1("lang", ("arg_error",))?,));
    let (low, count, delete) = match parameters.len()? {
        1 => {
            let parsed = py
                .import("builtins")?
                .call_method1("int", (parameters.get_item(0)?,));
            let Some(count) = parsed.ok().and_then(|v| v.extract::<u64>().ok()) else {
                return invalid();
            };
            (0, count, true)
        }
        0 => {
            let reply = if modify {
                message.getattr("reply_to_msg_id")?
            } else {
                let reply = message.getattr("reply_to_message")?;
                if reply.is_none() {
                    return invalid();
                }
                reply.getattr("id")?
            };
            let Some(low) = reply.extract::<Option<i64>>()?.filter(|id| *id != 0) else {
                return invalid();
            };
            let high: i64 = message.getattr("id")?.extract()?;
            (
                if modify { low } else { low.saturating_sub(1) },
                high.saturating_sub(low).max(0) as u64,
                false,
            )
        }
        _ => return invalid(),
    };
    let client = match bot {
        Some(client) => client.clone(),
        None => message.getattr("client")?,
    };
    let high: i64 = message.getattr("id")?.extract()?;
    let after = py.import("functools")?.call_method1(
        "partial",
        (
            wrap_pyfunction!(history, module)?,
            client,
            message,
            low,
            high,
            count,
        ),
    )?;
    let pending = if delete {
        message.call_method0("delete")?
    } else {
        py.None().into_bound(py)
    };
    module
        .getattr("_async")?
        .call_method1("then", (pending, after))
}

#[pyfunction(pass_module, name = "self_prune")]
fn pyro_prune<'py>(
    module: &Bound<'py, PyModule>,
    bot: &Bound<'py, PyAny>,
    message: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    run_self_prune(module, Some(bot), message)
}
#[pyfunction(pass_module, name = "self_prune")]
fn modify_prune<'py>(
    module: &Bound<'py, PyModule>,
    message: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    run_self_prune(module, None, message)
}

#[pyfunction(pass_module)]
fn selfprune<'py>(
    module: &Bound<'py, PyModule>,
    context: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let command = module.getattr("self_prune")?;
    if module.getattr("_modify")?.is_truthy()? {
        command.call1((context,))
    } else {
        command.call1((module.getattr("bot")?, context))
    }
}

pub(crate) fn add<'py>(
    py: Python<'py>,
    modules: &Bound<'py, PyDict>,
    bot: &Bound<'py, PyModule>,
    modify: bool,
) -> PyResult<()> {
    let module = new_module(py, "pagermaid.modules.prune")?;
    export(&module, bot, &["bot", "lang", "_async"])?;
    module.setattr("_modify", modify)?;
    if modify {
        module.add_function(wrap_pyfunction!(modify_prune, &module)?)?;
        module.add_function(wrap_pyfunction!(modify_notice, &module)?)?;
    } else {
        module.add_function(wrap_pyfunction!(pyro_prune, &module)?)?;
        module.add_function(wrap_pyfunction!(pyro_notice, &module)?)?;
    }
    asynchronous(&module, "send_prune_notify")?;
    asynchronous(&module, "self_prune")?;
    let handler = module.getattr("self_prune")?;
    let bound = if modify {
        handler.clone()
    } else {
        py.import("functools")?
            .call_method1("partial", (&handler, bot.getattr("bot")?))?
    };
    handler.setattr("handler", bound)?;
    module.add_function(wrap_pyfunction!(selfprune, &module)?)?;
    asynchronous(&module, "selfprune")?;
    insert_module(modules, &module)
}
