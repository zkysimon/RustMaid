use std::path::PathBuf;

use pyo3::{
    exceptions::{PyAttributeError, PyValueError},
    prelude::*,
    types::{PyBytes, PyDict, PyModule, PyTuple},
};

use crate::{export, helpers::asynchronous, insert_module, item, new_module};

fn modify(module: &Bound<'_, PyModule>) -> PyResult<bool> {
    module.getattr("pgm_telethon")?.is_truthy()
}

pub(crate) fn optional<'py>(
    value: &Bound<'py, PyAny>,
    name: &str,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    match value.getattr(name) {
        Ok(value) if !value.is_none() => Ok(Some(value)),
        Ok(_) => Ok(None),
        Err(err) if err.is_instance_of::<PyAttributeError>(value.py()) => Ok(None),
        Err(err) => Err(err),
    }
}

pub(crate) fn sender<'py>(
    message: &Bound<'py, PyAny>,
    modify: bool,
) -> PyResult<Bound<'py, PyAny>> {
    if modify {
        return message.getattr("sender_id");
    }
    if let Some(user) = optional(message, "from_user")? {
        return user.getattr("id");
    }
    message.getattr("sender_chat")?.getattr("id")
}

pub(crate) fn chat<'py>(message: &Bound<'py, PyAny>, modify: bool) -> PyResult<Bound<'py, PyAny>> {
    if modify {
        message.getattr("chat_id")
    } else {
        message.getattr("chat")?.getattr("id")
    }
}

#[pyfunction]
fn get_permission_name(is_plugin: bool, need_admin: bool, command: &str) -> String {
    let namespace = match (is_plugin, need_admin) {
        (true, true) => "plugins_root",
        (true, false) => "plugins",
        (false, true) => "system",
        (false, false) => "modules",
    };
    format!("{namespace}.{command}")
}

#[pyfunction(pass_module)]
fn from_self(module: &Bound<'_, PyModule>, message: &Bound<'_, PyAny>) -> PyResult<bool> {
    let modify = modify(module)?;
    let (out, user) = if modify {
        ("out", "sender")
    } else {
        ("outgoing", "from_user")
    };
    if optional(message, out)?
        .map(|v| v.is_truthy())
        .transpose()?
        .unwrap_or(false)
    {
        return Ok(true);
    }
    match optional(message, user)? {
        Some(user) => Ok(optional(&user, "is_self")?
            .map(|v| v.is_truthy())
            .transpose()?
            .unwrap_or(false)),
        None => Ok(false),
    }
}

#[pyfunction(pass_module)]
fn from_msg_get_sudo_uid<'py>(
    module: &Bound<'py, PyModule>,
    message: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let modify = modify(module)?;
    let sender = sender(message, modify)?;
    if module.call_method0("get_sudo_list")?.contains(&sender)? {
        Ok(sender)
    } else {
        chat(message, modify)
    }
}

#[pyfunction(pass_module)]
fn check_manage_subs(module: &Bound<'_, PyModule>, message: &Bound<'_, PyAny>) -> PyResult<bool> {
    Ok(from_self(module, message)?
        || module
            .call_method1(
                "enforce_permission",
                (
                    from_msg_get_sudo_uid(module, message)?,
                    "modules.manage_subs",
                ),
            )?
            .is_truthy()?)
}

#[pyfunction]
fn constant<'py>(value: Bound<'py, PyAny>, _result: &Bound<'py, PyAny>) -> Bound<'py, PyAny> {
    value
}

pub(crate) fn constant_after<'py>(
    module: &Bound<'py, PyModule>,
    pending: &Bound<'py, PyAny>,
    value: Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let after = py
        .import("functools")?
        .call_method1("partial", (wrap_pyfunction!(constant, py)?, value))?;
    module
        .getattr("_async")?
        .call_method1("then", (pending, after))
}

#[pyfunction(pass_module, name = "_disable_log")]
fn disable_log(module: &Bound<'_, PyModule>, _exc: &Bound<'_, PyAny>) -> PyResult<()> {
    let config = module.getattr("Config")?;
    config.setattr("LOG", false)?;
    config.setattr("LOG_ID", "me")
}

fn send_log<'py>(
    module: &Bound<'py, PyModule>,
    message: &str,
    notice: bool,
    archived: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let none = py.None().into_bound(py);
    module
        .getattr("logs")?
        .call_method1("info", (message.replace('`', "\""),))?;
    let config = module.getattr("Config")?;
    if !config.getattr("LOG")?.is_truthy()? {
        return Ok(none);
    }
    let mut target = config.getattr("LOG_ID")?;
    let modify = modify(module)?;
    let kwargs = PyDict::new(py);
    if archived && modify {
        target = match py.import("builtins")?.call_method1("int", (target,)) {
            Ok(id) => id,
            Err(err) if err.is_instance_of::<PyValueError>(py) => return Ok(none),
            Err(err) => return Err(err),
        };
    } else if !archived {
        let schedule = if notice {
            let dt = py.import("datetime")?;
            let delta = dt.call_method1("timedelta", (0, 3))?;
            dt.getattr("datetime")?
                .call_method0("now")?
                .call_method1("__add__", (delta,))?
        } else {
            none.clone()
        };
        kwargs.set_item(if modify { "schedule" } else { "schedule_date" }, schedule)?;
    }
    let pending =
        module
            .getattr("bot")?
            .call_method("send_message", (target, message), Some(&kwargs));
    if archived {
        return constant_after(module, &pending?, none);
    }
    match pending {
        Ok(sent) => {
            let args = PyDict::new(py);
            args.set_item("failure", module.getattr("_disable_log")?)?;
            module.getattr("_async")?.call_method(
                "then",
                (constant_after(module, &sent, none)?,),
                Some(&args),
            )
        }
        Err(err) if err.is_instance_of::<pyo3::exceptions::PyException>(py) => {
            disable_log(module, err.value(py))?;
            Ok(none)
        }
        Err(error) => Err(error),
    }
}

#[pyfunction(pass_module, signature=(message, notice=false))]
fn log<'py>(
    module: &Bound<'py, PyModule>,
    message: &str,
    notice: bool,
) -> PyResult<Bound<'py, PyAny>> {
    send_log(module, message, notice, false)
}

#[pyfunction(pass_module, name = "_archived_log")]
fn archived_log<'py>(module: &Bound<'py, PyModule>, message: &str) -> PyResult<Bound<'py, PyAny>> {
    send_log(module, message, false, true)
}

#[pyfunction]
fn edit_or_reply<'py>(
    fallback: &Bound<'py, PyAny>,
    method: &str,
    text: &Bound<'py, PyAny>,
    options: &Bound<'py, PyDict>,
    reply: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let target = if reply.is_none() { fallback } else { reply };
    target.call_method(method, (text,), Some(options))
}

fn edit_action<'py>(
    module: &Bound<'py, PyModule>,
    message: &Bound<'py, PyAny>,
    text: &Bound<'py, PyAny>,
    delay: f64,
    parse_mode: &Bound<'py, PyAny>,
    preview: Option<bool>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let modify = modify(module)?;
    let sudo = module
        .call_method0("get_sudo_list")?
        .contains(sender(message, modify)?)?;
    let kwargs = PyDict::new(py);
    kwargs.set_item(
        if modify {
            "link_preview"
        } else {
            "disable_web_page_preview"
        },
        preview,
    )?;
    kwargs.set_item("parse_mode", parse_mode)?;
    let glue = module.getattr("_async")?;
    let partial = py.import("functools")?.getattr("partial")?;
    let edited = if sudo {
        let reply = if modify {
            message.call_method0("get_reply_message")?
        } else {
            message.getattr("reply_to_message")?
        };
        let action = partial.call1((
            wrap_pyfunction!(edit_or_reply, py)?,
            message,
            "reply",
            text,
            kwargs,
        ))?;
        glue.call_method1("then", (reply, action))?
    } else {
        message.call_method("edit", (text,), Some(&kwargs))?
    };
    let wait = PyDict::new(py);
    wait.set_item("delay", delay)?;
    let delete = partial.call((glue.getattr("delayed_delete")?,), Some(&wait))?;
    glue.call_method1("then", (edited, delete))
}

#[pyfunction(pass_module, name="edit_delete", signature=(message, text, time=5.0, parse_mode=None, disable_web_page_preview=None),
    text_signature="($module, message, text, time=5, parse_mode=None, disable_web_page_preview=None)")]
fn pyro_edit<'py>(
    module: &Bound<'py, PyModule>,
    message: &Bound<'py, PyAny>,
    text: &Bound<'py, PyAny>,
    time: f64,
    parse_mode: Option<Bound<'py, PyAny>>,
    disable_web_page_preview: Option<bool>,
) -> PyResult<Bound<'py, PyAny>> {
    let mode = parse_mode.unwrap_or_else(|| module.py().None().into_bound(module.py()));
    edit_action(module, message, text, time, &mode, disable_web_page_preview)
}

#[pyfunction(pass_module, name="edit_delete", signature=(message, text, time=5.0, parse_mode=Python::with_gil(|py| PyTuple::empty(py).into_any().unbind()), disable_web_page_preview=None),
    text_signature="($module, message, text, time=5, parse_mode=(), disable_web_page_preview=None)")]
fn modify_edit<'py>(
    module: &Bound<'py, PyModule>,
    message: &Bound<'py, PyAny>,
    text: &Bound<'py, PyAny>,
    time: f64,
    parse_mode: Py<PyAny>,
    disable_web_page_preview: Option<bool>,
) -> PyResult<Bound<'py, PyAny>> {
    edit_action(
        module,
        message,
        text,
        time,
        parse_mode.bind(module.py()),
        disable_web_page_preview,
    )
}

#[pyfunction(pass_module)]
fn reply_text<'py>(
    module: &Bound<'py, PyModule>,
    reply: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if !reply.is_none() {
        if let Some(text) = optional(reply, "text")? {
            if text.is_truthy()? {
                return Ok(text);
            }
        }
    }
    Err(PyValueError::new_err(
        module
            .call_method1("lang", ("msg_ValueError",))?
            .str()?
            .to_string(),
    ))
}

#[pyfunction(pass_module)]
fn obtain_message<'py>(
    module: &Bound<'py, PyModule>,
    context: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let text = context.getattr("arguments")?;
    if text.is_truthy()? {
        return Ok(text);
    }
    let reply = if modify(module)? {
        context.call_method0("get_reply_message")?
    } else {
        context.getattr("reply_to_message")?
    };
    module
        .getattr("_async")?
        .call_method1("then", (reply, wrap_pyfunction!(reply_text, module)?))
}

#[pyfunction(pass_module, signature=(plaintext, chat_id, file_name, reply_id=None, caption=None))]
fn attach_log<'py>(
    module: &Bound<'py, PyModule>,
    plaintext: &str,
    chat_id: &Bound<'py, PyAny>,
    file_name: PathBuf,
    reply_id: Option<&Bound<'py, PyAny>>,
    caption: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let file = py
        .import("io")?
        .call_method1("BytesIO", (PyBytes::new(py, plaintext.as_bytes()),))?;
    file.setattr(
        "name",
        file_name
            .file_name()
            .ok_or_else(|| PyValueError::new_err("expected a log filename"))?,
    )?;
    let modify = modify(module)?;
    let kwargs = PyDict::new(py);
    kwargs.set_item(
        if modify {
            "reply_to"
        } else {
            "reply_to_message_id"
        },
        reply_id,
    )?;
    kwargs.set_item("caption", caption)?;
    let sent = module.getattr("bot")?.call_method(
        if modify { "send_file" } else { "send_document" },
        (chat_id, file),
        Some(&kwargs),
    )?;
    constant_after(module, &sent, py.None().into_bound(py))
}

pub(crate) fn add<'py>(
    py: Python<'py>,
    modules: &Bound<'py, PyDict>,
    services: &Bound<'py, PyModule>,
    utils: &Bound<'py, PyModule>,
    modify: bool,
) -> PyResult<()> {
    let listener = new_module(py, "pagermaid.utils.listener")?;
    let bot = new_module(py, "pagermaid.utils.bot_utils")?;
    for module in [&listener, &bot] {
        module.setattr("pgm_telethon", modify)?;
        module.setattr(
            "get_sudo_list",
            item(modules, "pagermaid.dependence")?.getattr("get_sudo_list")?,
        )?;
    }
    listener.setattr(
        "enforce_permission",
        item(modules, "pagermaid.group_manager")?.getattr("enforce_permission")?,
    )?;
    listener.setattr(
        "status_sudo",
        item(modules, "pagermaid.dependence")?.getattr("status_sudo")?,
    )?;
    crate::filters::add(
        &listener,
        &item(modules, "pagermaid.static")?.getattr("_async")?,
        modify,
    )?;
    listener.add_function(wrap_pyfunction!(from_self, &listener)?)?;
    listener.add_function(wrap_pyfunction!(from_msg_get_sudo_uid, &listener)?)?;
    listener.add_function(wrap_pyfunction!(check_manage_subs, &listener)?)?;
    listener.add_function(wrap_pyfunction!(get_permission_name, &listener)?)?;
    crate::function_exports(
        &listener,
        &item(modules, "pagermaid.static")?.getattr("_async")?,
        &[
            "from_self",
            "from_msg_get_sudo_uid",
            "check_manage_subs",
            "get_permission_name",
        ],
    )?;
    let help = new_module(py, "pagermaid.modules.help")?;
    export(&help, &listener, &["from_msg_get_sudo_uid"])?;
    export(&bot, services, &["bot", "logs"])?;
    bot.setattr(
        "_async",
        item(modules, "pagermaid.static")?.getattr("_async")?,
    )?;
    bot.setattr(
        "Config",
        item(modules, "pagermaid.config")?.getattr("Config")?,
    )?;
    bot.setattr("lang", utils.getattr("lang")?)?;
    bot.add_function(wrap_pyfunction!(disable_log, &bot)?)?;
    bot.add_function(wrap_pyfunction!(log, &bot)?)?;
    bot.add_function(wrap_pyfunction!(archived_log, &bot)?)?;
    bot.add_function(wrap_pyfunction!(obtain_message, &bot)?)?;
    bot.add_function(wrap_pyfunction!(attach_log, &bot)?)?;

    if modify {
        bot.add_function(wrap_pyfunction!(modify_edit, &bot)?)?;
    } else {
        bot.add_function(wrap_pyfunction!(pyro_edit, &bot)?)?;
    }
    for name in [
        "log",
        "_archived_log",
        "edit_delete",
        "obtain_message",
        "attach_log",
    ] {
        asynchronous(&bot, name)?;
    }
    export(utils, &listener, &["from_self"])?;
    export(
        utils,
        &bot,
        &["edit_delete", "obtain_message", "attach_log"],
    )?;
    crate::attachments::install(&bot, utils, modify)?;
    item(modules, "pagermaid")?.setattr("log", bot.getattr("_archived_log")?)?;
    for module in [&bot, &listener, &help] {
        insert_module(modules, module)?;
    }
    crate::prune::add(py, modules, &bot, modify)
}
