//! v1 plugin annotation classes. Subclass the SDK types without changing their
//! identity or taking ownership of the worker's Telegram connections.
use crate::{class, export, insert_module, item, new_module};
use pyo3::{
    prelude::*,
    types::{PyDict, PyModule, PyTuple},
};

pub(crate) fn method<'py, T>(
    glue: &Bound<'py, PyAny>,
    function: &Bound<'py, T>,
    asynchronous: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let method = glue.call_method1("method_adapter", (function.as_any(),))?;
    if asynchronous {
        glue.call_method1("coroutine", (method,))
    } else {
        Ok(method)
    }
}

pub(crate) fn constructor<'py, T>(
    glue: &Bound<'py, PyAny>,
    function: &Bound<'py, T>,
) -> PyResult<Bound<'py, PyAny>> {
    let init = method(glue, function, false)?;
    // CPython 3.13 otherwise unwraps the Python constructor to a builtin and
    // rejects its signature when inspecting the class.
    let signature = glue
        .py()
        .import("inspect")?
        .call_method1("signature", (function.as_any(),))?;
    init.setattr("__signature__", signature)?;
    Ok(init)
}

fn args_with<'py>(
    py: Python<'py>,
    first: Vec<Bound<'py, PyAny>>,
    rest: &Bound<'py, PyTuple>,
) -> PyResult<Bound<'py, PyTuple>> {
    PyTuple::new(py, first.into_iter().chain(rest.iter()).collect::<Vec<_>>())
}

#[pyfunction(pass_module, signature=(instance, *args, **kwargs), text_signature="($module, self, *args, **kwargs)")]
fn init_client(
    module: &Bound<'_, PyModule>,
    instance: Bound<'_, PyAny>,
    args: &Bound<'_, PyTuple>,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<()> {
    let base = module.getattr("OldClient")?;
    base.call_method(
        "__init__",
        args_with(module.py(), vec![instance.clone()], args)?,
        kwargs,
    )?;
    instance.setattr("_pagermaid_legacy_types", module)
}

fn client_method<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    name: &str,
) -> PyResult<Bound<'py, PyAny>> {
    // The worker binds its conversation manager to the actual SDK instance.
    // Independent SDK clients retain their own native implementation.
    if let Some(bound) = instance
        .getattr("__dict__")?
        .downcast::<PyDict>()?
        .get_item(name)?
    {
        return Ok(bound);
    }
    module
        .getattr("OldClient")?
        .getattr(name)?
        .call_method1("__get__", (instance, instance.get_type()))
}

#[pyfunction(pass_module, signature=(instance, chat_id, filters=None, timeout=None), text_signature="($module, self, chat_id, filters=None, timeout=None)")]
fn listen<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    chat_id: &Bound<'py, PyAny>,
    filters: Option<&Bound<'py, PyAny>>,
    timeout: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    client_method(module, instance, "listen")?.call1((chat_id, filters, timeout))
}

#[pyfunction(pass_module, signature=(instance, chat_id, text, filters=None, timeout=None, *args, **kwargs), text_signature="($module, self, chat_id, text, filters=None, timeout=None, *args, **kwargs)")]
fn ask<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    chat_id: Bound<'py, PyAny>,
    text: Bound<'py, PyAny>,
    filters: Option<Bound<'py, PyAny>>,
    timeout: Option<Bound<'py, PyAny>>,
    args: &Bound<'py, PyTuple>,
    kwargs: Option<&Bound<'py, PyDict>>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let none = || py.None().into_bound(py);
    let args = args_with(
        py,
        vec![
            chat_id,
            text,
            filters.unwrap_or_else(none),
            timeout.unwrap_or_else(none),
        ],
        args,
    )?;
    client_method(module, instance, "ask")?.call(args, kwargs)
}

#[pyfunction(pass_module, text_signature = "($module, self, chat_id)")]
fn cancel_listener(
    module: &Bound<'_, PyModule>,
    instance: &Bound<'_, PyAny>,
    chat_id: &Bound<'_, PyAny>,
) -> PyResult<()> {
    client_method(module, instance, "cancel_listener")?.call1((chat_id,))?;
    Ok(())
}

#[pyfunction(pass_module, text_signature = "($module, self)")]
fn cancel_all_listeners(module: &Bound<'_, PyModule>, instance: &Bound<'_, PyAny>) -> PyResult<()> {
    client_method(module, instance, "cancel_all_listeners")?.call0()?;
    Ok(())
}

#[pyfunction(pass_module,signature=(instance,chat_id,once_timeout=60,filters=None),text_signature="($module, self, chat_id, once_timeout=60, filters=None)")]
fn conversation<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    chat_id: &Bound<'py, PyAny>,
    once_timeout: i64,
    filters: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    client_method(module, instance, "conversation")?.call1((chat_id, once_timeout, filters))
}

#[pyfunction(pass_module, text_signature = "($module, self)")]
fn get_dialogs_list<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let iterator = instance.call_method0(if module.getattr("_modify")?.is_truthy()? {
        "iter_dialogs"
    } else {
        "get_dialogs"
    })?;
    module
        .getattr("_glue")?
        .call_method1("collect", (iterator,))
}

#[pyfunction(pass_module, signature=(instance,delay=60.0),text_signature="($module, self, delay=60)")]
fn delay_delete(
    module: &Bound<'_, PyModule>,
    instance: &Bound<'_, PyAny>,
    delay: f64,
) -> PyResult<()> {
    module.call_method1("_schedule_delete", (instance, delay))?;
    Ok(())
}

#[pyfunction]
fn delete_failed(_error: &Bound<'_, PyAny>) -> bool {
    false
}

fn best_effort<'py>(
    module: &Bound<'py, PyModule>,
    pending: PyResult<Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    match pending {
        Ok(pending) => module.getattr("_glue")?.call_method1(
            "then",
            (pending, py.None(), wrap_pyfunction!(delete_failed, py)?),
        ),
        Err(error) if error.is_instance_of::<pyo3::exceptions::PyException>(py) => {
            Ok(false.into_pyobject(py)?.to_owned().into_any())
        }
        Err(error) => Err(error),
    }
}

#[pyfunction(pass_module, name="safe_delete", signature=(instance,revoke=true),text_signature="($module, self, revoke=True)")]
fn pyro_delete<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    revoke: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let pending = (|| {
        let options = PyDict::new(module.py());
        options.set_item("chat_id", instance.getattr("chat")?.getattr("id")?)?;
        options.set_item("message_ids", instance.getattr("id")?)?;
        options.set_item("revoke", revoke)?;
        instance
            .getattr("_client")?
            .call_method("delete_messages", (), Some(&options))
    })();
    best_effort(module, pending)
}

#[pyfunction(pass_module, name = "safe_delete", text_signature = "($module, self)")]
fn modify_delete<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    best_effort(module, instance.call_method0("delete"))
}

#[pyfunction]
fn text_of<'py>(reply: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    if reply.is_none() {
        Ok(reply.clone())
    } else {
        reply.getattr("text")
    }
}

#[pyfunction(pass_module, text_signature = "($module, self)")]
fn obtain_message<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if let Some(value) = crate::messaging::optional(instance, "arguments")? {
        if value.is_truthy()? {
            return Ok(value);
        }
    }
    if module.getattr("_modify")?.is_truthy()? {
        module.getattr("_glue")?.call_method1(
            "then",
            (
                instance.call_method0("get_reply_message")?,
                wrap_pyfunction!(text_of, module)?,
            ),
        )
    } else {
        text_of(&instance.getattr("reply_to_message")?)
    }
}

#[pyfunction(text_signature = "(self)")]
fn obtain_user<'py>(instance: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let py = instance.py();
    let reply = instance.getattr("reply_to_message")?;
    if !reply.is_none() {
        let user = reply.getattr("from_user")?;
        if !user.is_none() {
            return user.getattr("id");
        }
    }
    if let Some(arguments) = crate::messaging::optional(instance, "parameter")? {
        if arguments.len()? == 1 {
            let arg = arguments.get_item(0)?;
            if arg.call_method0("isdecimal")?.is_truthy()? {
                return py.import("builtins")?.call_method1("int", (arg,));
            }
            let entities = instance.getattr("entities")?;
            if !entities.is_none() {
                for entity in entities.try_iter()? {
                    let entity = entity?;
                    if entity.getattr("type")?.eq(py
                        .import("pyrogram.enums")?
                        .getattr("MessageEntityType")?
                        .getattr("TEXT_MENTION")?)?
                    {
                        let user = entity.getattr("user")?;
                        if !user.is_none() {
                            return user.getattr("id");
                        }
                    }
                }
            }
        }
    }
    let chat = instance.getattr("chat")?;
    if !chat.is_none()
        && chat.getattr("type")?.eq(py
            .import("pyrogram.enums")?
            .getattr("ChatType")?
            .getattr("PRIVATE")?)?
    {
        return chat.getattr("id");
    }
    Ok(py.None().into_bound(py))
}

#[pyfunction(signature=(instance,chat_id,filters=None,timeout=None),text_signature="(self, chat_id, filters=None, timeout=None)")]
fn chat_listen<'py>(
    instance: &Bound<'py, PyAny>,
    chat_id: &Bound<'py, PyAny>,
    filters: Option<&Bound<'py, PyAny>>,
    timeout: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    instance
        .getattr("_client")?
        .call_method1("listen", (chat_id, filters, timeout))
}

#[pyfunction(signature=(instance,chat_id,text,filters=None,timeout=None,*args,**kwargs),text_signature="(self, chat_id, text, filters=None, timeout=None, *args, **kwargs)")]
fn chat_ask<'py>(
    instance: &Bound<'py, PyAny>,
    chat_id: Bound<'py, PyAny>,
    text: Bound<'py, PyAny>,
    filters: Option<Bound<'py, PyAny>>,
    timeout: Option<Bound<'py, PyAny>>,
    args: &Bound<'py, PyTuple>,
    kwargs: Option<&Bound<'py, PyDict>>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = instance.py();
    let none = || py.None().into_bound(py);
    let args = args_with(
        py,
        vec![
            chat_id,
            text,
            filters.unwrap_or_else(none),
            timeout.unwrap_or_else(none),
        ],
        args,
    )?;
    instance
        .getattr("_client")?
        .call_method("ask", args, kwargs)
}

#[pyfunction(text_signature = "(self, chat_id)")]
fn chat_cancel(instance: &Bound<'_, PyAny>, chat_id: &Bound<'_, PyAny>) -> PyResult<()> {
    instance
        .getattr("_client")?
        .call_method1("cancel_listener", (chat_id,))?;
    Ok(())
}

pub(crate) fn add<'py>(
    py: Python<'py>,
    modules: &Bound<'py, PyDict>,
    shared: &Bound<'py, PyDict>,
    modify: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let key = if modify {
        "_modify_sdk_types"
    } else {
        "_pyro_sdk_types"
    };
    let native = match shared.get_item(key)? {
        Some(module) => module.downcast_into::<PyModule>()?,
        None => {
            let module = new_module(py, "pagermaid.enums._client")?;
            let (client, msg) = if modify {
                (
                    py.import("telethon")?.getattr("TelegramClient")?,
                    py.import("telethon.tl.patched")?.getattr("Message")?,
                )
            } else {
                (
                    py.import("pyrogram")?.getattr("Client")?,
                    py.import("pyrogram.types")?.getattr("Message")?,
                )
            };
            let glue = item(modules, "pagermaid.static")?.getattr("_async")?;
            module.setattr("_glue", &glue)?;
            module.setattr("_modify", modify)?;
            module.setattr(
                "_schedule_delete",
                item(modules, "pagermaid.dependence")?.getattr("add_delete_message_job")?,
            )?;
            module.setattr("OldClient", &client)?;
            module.setattr("OldMessage", &msg)?;
            let attrs = || -> PyResult<Bound<'py, PyDict>> {
                let d = PyDict::new(py);
                d.set_item("__module__", "pagermaid.enums._client")?;
                Ok(d)
            };
            let c = attrs()?;
            let m = attrs()?;
            c.set_item("job", py.None())?;
            c.set_item(
                "__init__",
                constructor(&glue, &wrap_pyfunction!(init_client, &module)?)?,
            )?;
            let dialogs = method(&glue, &wrap_pyfunction!(get_dialogs_list, &module)?, true)?;
            let cache = item(modules, "pagermaid.common.cache")?
                .getattr("cache")?
                .call1((3600,))?;
            c.set_item("get_dialogs_list", cache.call1((dialogs,))?)?;
            m.set_item(
                "delay_delete",
                method(&glue, &wrap_pyfunction!(delay_delete, &module)?, true)?,
            )?;
            m.set_item(
                "obtain_message",
                method(&glue, &wrap_pyfunction!(obtain_message, &module)?, modify)?,
            )?;
            if modify {
                c.set_item("me", py.None())?;
                m.set_item(
                    "safe_delete",
                    method(&glue, &wrap_pyfunction!(modify_delete, &module)?, true)?,
                )?;
            } else {
                for (name, raw, asynchronous) in [
                    ("ask", wrap_pyfunction!(ask, &module)?, true),
                    ("listen", wrap_pyfunction!(listen, &module)?, true),
                    (
                        "cancel_listener",
                        wrap_pyfunction!(cancel_listener, &module)?,
                        false,
                    ),
                    (
                        "cancel_all_listeners",
                        wrap_pyfunction!(cancel_all_listeners, &module)?,
                        false,
                    ),
                    (
                        "conversation",
                        wrap_pyfunction!(conversation, &module)?,
                        false,
                    ),
                ] {
                    c.set_item(name, method(&glue, &raw, asynchronous)?)?;
                }
                m.set_item(
                    "safe_delete",
                    method(&glue, &wrap_pyfunction!(pyro_delete, &module)?, true)?,
                )?;
                m.set_item(
                    "obtain_user",
                    method(&glue, &wrap_pyfunction!(obtain_user, py)?, false)?,
                )?;
                m.set_item("forum_topic", py.None())?;
                let chat = py.import("pyrogram.types")?.getattr("Chat")?;
                let a = attrs()?;
                a.set_item("is_forum", py.None())?;
                a.set_item(
                    "listen",
                    method(&glue, &wrap_pyfunction!(chat_listen, py)?, true)?,
                )?;
                a.set_item(
                    "ask",
                    method(&glue, &wrap_pyfunction!(chat_ask, py)?, true)?,
                )?;
                a.set_item(
                    "cancel_listener",
                    method(&glue, &wrap_pyfunction!(chat_cancel, py)?, false)?,
                )?;
                module.setattr("Chat", class(py, "Chat", &chat, &a)?)?;
                module.setattr("OldChat", chat)?;
                module.setattr("Dialog", py.import("pyrogram.types")?.getattr("Dialog")?)?;
            }
            module.setattr("Client", class(py, "Client", &client, &c)?)?;
            module.setattr("Message", class(py, "Message", &msg, &m)?)?;
            shared.set_item(key, &module)?;
            module
        }
    };
    insert_module(modules, &native)?;
    let enums = new_module(py, "pagermaid.enums")?;
    export(&enums, &native, &["Client", "Message"])?;
    enums.setattr(
        "AsyncIOScheduler",
        py.import("apscheduler.schedulers.asyncio")?
            .getattr("AsyncIOScheduler")?,
    )?;
    enums.setattr(
        "SqliteDict",
        py.import("sqlitedict")?.getattr("SqliteDict")?,
    )?;
    enums.setattr("AsyncClient", py.import("httpx2")?.getattr("AsyncClient")?)?;
    enums.setattr("Logger", py.import("logging")?.getattr("Logger")?)?;
    insert_module(modules, &enums)?;
    native.getattr("Message")
}
