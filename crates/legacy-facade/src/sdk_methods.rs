//! Native class extensions for bound SDK clients and for SDK objects retrieved
//! independently by plugins. Per-client service bindings select the instance.
use crate::{conversation, dialect::Dialect, message::MessageApi};
use pyo3::{
    exceptions::PyAttributeError,
    prelude::*,
    types::{PyDict, PyList, PyModule, PyTuple},
};

mod handler_list;
mod message_handlers;
pub(crate) use message_handlers::{observe_wait, route_callback, runs_in_executor, sdk_call};

type Change = (Py<PyAny>, String, Option<Py<PyAny>>, Py<PyAny>);

#[pyclass]
struct Extensions {
    changes: Vec<Change>,
    // Bound SDK objects may be shared by overlapping generations in one interpreter.
    instances: Vec<(usize, Change)>,
    users: usize,
    handler_priority: Option<Py<PyModule>>,
    pyro_handlers: Option<Py<PyDict>>,
    listener_cancelled: Option<Py<PyAny>>,
}

impl Extensions {
    fn expose(&self, views: &Bound<'_, PyDict>) -> PyResult<()> {
        if let Some(glue) = &self.pyro_handlers {
            message_handlers::expose(glue.bind(views.py()), views)?;
        }
        if let Some(module) = &self.handler_priority {
            let module = module.bind(views.py());
            views.set_item(module.name()?, module)?;
            views
                .get_item("pyromod.utils")?
                .unwrap()
                .setattr("handler_priority", module)?;
            views
                .get_item("pyromod.listen.listen")?
                .unwrap()
                .setattr("HandlerList", module.getattr("HandlerList")?)?;
        }
        Ok(())
    }

    fn set(
        &mut self,
        class: &Bound<'_, PyAny>,
        name: &str,
        value: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let attrs = class.getattr("__dict__")?;
        let old = if attrs.contains(name)? {
            Some(attrs.get_item(name)?.unbind())
        } else {
            None
        };
        class.setattr(name, value)?;
        self.changes.push((
            class.clone().unbind(),
            name.to_owned(),
            old,
            value.clone().unbind(),
        ));
        Ok(())
    }

    fn restore(&mut self, py: Python<'_>) -> PyResult<()> {
        for (class, key, old, installed) in self.changes.drain(..).rev() {
            let class = class.bind(py);
            let attrs = class.getattr("__dict__")?;
            if !attrs.contains(&key)? || !attrs.get_item(&key)?.is(installed.bind(py)) {
                continue;
            }
            if let Some(original) = old {
                class.setattr(key.as_str(), original)?;
            } else {
                class.delattr(key.as_str())?;
            }
        }
        Ok(())
    }
}

fn adapter<'py>(
    module: &Bound<'py, PyModule>,
    function: &Bound<'py, PyAny>,
    asynchronous: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let glue = module.getattr("helpers")?;
    let bound = glue.call_method1("method_adapter", (function,))?;
    if asynchronous {
        glue.call_method1("coroutine", (bound,))
    } else {
        Ok(bound)
    }
}

/// Forward class calls through the same service annotation methods as the
/// facade. A live SDK message selects its scheduler through its own client.
#[pyclass]
struct ServiceMethod {
    group: &'static str,
    name: String,
    fallback: Py<PyAny>,
}

#[pymethods]
impl ServiceMethod {
    #[pyo3(signature=(*args, **kwargs))]
    fn __call__<'py>(
        &self,
        py: Python<'py>,
        args: &Bound<'py, PyTuple>,
        kwargs: Option<&Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let receiver = args.get_item(0)?;
        let client = if self.group == "Client" {
            receiver
        } else {
            receiver.getattr("_client")?
        };
        let method = if let Some(api) = client.getattr("_pagermaid_legacy_types").ok() {
            api.getattr(self.group)?.getattr(self.name.as_str())?
        } else {
            self.fallback.bind(py).clone()
        };
        method.call(args, kwargs)
    }
}

fn forwarded<'py>(
    module: &Bound<'py, PyModule>,
    types: &Bound<'py, PyAny>,
    group: &'static str,
    name: &str,
    asynchronous: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let implementation = types.getattr(group)?.getattr(name)?;
    let delegate = Bound::new(
        py,
        ServiceMethod {
            group,
            name: name.to_owned(),
            fallback: implementation.clone().unbind(),
        },
    )?;
    let method = adapter(module, delegate.as_any(), asynchronous)?;
    py.import("functools")?
        .call_method1("update_wrapper", (method, implementation))
}

fn bind_dialogs<'py>(module: &Bound<'py, PyModule>, client: &Bound<'py, PyAny>) -> PyResult<()> {
    if client.hasattr("_pagermaid_dialogs")? {
        return Ok(());
    }
    // A client explicitly constructed by a plugin runs its own normal SDK
    // dispatcher. The worker account uses the host's once-per-update observer.
    let py = module.py();
    // The class patch can outlive its first worker. A child constructed by
    // a plugin uses that plugin's account conversation class and error types.
    let owner = crate::registration::calling_owner(py)?;
    let class = match owner {
        Some(owner) => conversation::bound_type(owner.borrow(py).client.bind(py))?,
        None => None,
    };
    let (errors, glue, helpers) = match class {
        Some(class) => (
            class.getattr("_errors")?,
            class.getattr("_glue")?,
            class.getattr("_handler_helpers")?,
        ),
        None => (
            module.getattr("errors")?,
            module.getattr("glue")?,
            module.getattr("helpers")?,
        ),
    };
    conversation::attach(
        py,
        client,
        &PyDict::new(py),
        &errors,
        glue.downcast::<PyModule>()?,
        &helpers,
    )?;
    // Let registered SDK handlers claim the reply through check -> callback.
    // The fallback also allows listen() on an otherwise empty SDK dispatcher.
    let handlers = py.import("pyrogram.handlers")?;
    let callback = module.getattr("helpers")?.call_method1(
        "coroutine",
        (wrap_pyfunction!(
            message_handlers::continue_propagation,
            py
        )?,),
    )?;
    for kind in ["MessageHandler", "EditedMessageHandler"] {
        let fallback = handlers.getattr(kind)?.call1((&callback,))?;
        let check = py.import("functools")?.call_method1(
            "partial",
            (
                wrap_pyfunction!(message_handlers::check_fallback, module)?,
                &fallback,
            ),
        )?;
        fallback.setattr("check", check)?;
        client.call_method1("add_handler", (fallback, i32::MAX))?;
    }
    Ok(())
}

#[pyfunction(name = "add_handler", signature=(instance, handler, group, first=false), text_signature="(self, handler, group, first=False)")]
pub(crate) fn dispatcher_add_handler<'py>(
    instance: &Bound<'py, PyAny>,
    handler: &Bound<'py, PyAny>,
    group: &Bound<'py, PyAny>,
    #[pyo3(from_py_with = PyAnyMethods::is_truthy)] first: bool,
) -> PyResult<Bound<'py, PyAny>> {
    if !first {
        return instance.call_method1("oldadd_handler", (handler, group));
    }
    let py = instance.py();
    let lock = instance.getattr("_groups_lock")?;
    lock.call_method0("acquire")?;
    let result = (|| {
        let groups = instance.call_method0("_copy_groups")?;
        insert_handler(&groups, handler, group, true)?;
        instance.setattr("groups", sorted_groups(&groups)?)?;
        Ok(py.None().into_bound(py))
    })();
    lock.call_method0("release")?;
    result
}

pub(crate) fn insert_handler(
    groups: &Bound<'_, PyAny>,
    handler: &Bound<'_, PyAny>,
    group: &Bound<'_, PyAny>,
    first: bool,
) -> PyResult<()> {
    let members = groups.call_method1("setdefault", (group, PyList::empty(groups.py())))?;
    let members = members.downcast::<PyList>()?;
    if first {
        members.insert(0, handler)
    } else {
        members.append(handler)
    }
}

pub(crate) fn sorted_groups<'py>(groups: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let py = groups.py();
    let sorted = py
        .import("builtins")?
        .call_method1("sorted", (groups.call_method0("items")?,))?;
    py.get_type::<PyDict>().call1((sorted,))
}

#[pyfunction(name = "__init__",pass_module,signature=(instance,*args,**kwargs),text_signature="($module, self, *args, **kwargs)")]
fn initialize(
    module: &Bound<'_, PyModule>,
    instance: &Bound<'_, PyAny>,
    args: &Bound<'_, PyTuple>,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<()> {
    instance.call_method("old__init__", args, kwargs)?;
    if module.getattr("modify")?.is_truthy()? {
        let handlers = module.getattr("HandlerList")?.call0()?;
        for existing in instance.getattr("_event_builders")?.try_iter()? {
            handlers.call_method1("append", (existing?,))?;
        }
        instance.setattr("_event_builders", handlers)?;
    } else {
        bind_dialogs(module, instance)?;
    }
    Ok(())
}

#[pyfunction(pass_module, text_signature = "($module, self, chat_id, future)")]
fn clear_listener(
    module: &Bound<'_, PyModule>,
    instance: &Bound<'_, PyAny>,
    chat_id: &Bound<'_, PyAny>,
    future: &Bound<'_, PyAny>,
) -> PyResult<()> {
    bind_dialogs(module, instance)?;
    instance
        .getattr("_pagermaid_dialogs")?
        .call_method1("clear_listener", (chat_id, future))?;
    Ok(())
}

fn peer_call<'py>(
    instance: &Bound<'py, PyAny>,
    name: &str,
    args: &Bound<'py, PyTuple>,
    kwargs: Option<&Bound<'py, PyDict>>,
) -> PyResult<Bound<'py, PyAny>> {
    let call_args = PyTuple::new(
        instance.py(),
        std::iter::once(instance.getattr("id")?)
            .chain(args.iter())
            .collect::<Vec<_>>(),
    )?;
    instance
        .getattr("_client")?
        .call_method(name, call_args, kwargs)
}

#[pyfunction(signature=(instance,*args,**kwargs),text_signature="(self, *args, **kwargs)")]
fn chat_ask<'py>(
    instance: &Bound<'py, PyAny>,
    args: &Bound<'py, PyTuple>,
    kwargs: Option<&Bound<'py, PyDict>>,
) -> PyResult<Bound<'py, PyAny>> {
    peer_call(instance, "ask", args, kwargs)
}

#[pyfunction(signature=(instance,*args,**kwargs),text_signature="(self, *args, **kwargs)")]
fn chat_listen<'py>(
    instance: &Bound<'py, PyAny>,
    args: &Bound<'py, PyTuple>,
    kwargs: Option<&Bound<'py, PyDict>>,
) -> PyResult<Bound<'py, PyAny>> {
    peer_call(instance, "listen", args, kwargs)
}

#[pyfunction(text_signature = "(self)")]
fn chat_cancel<'py>(instance: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    instance
        .getattr("_client")?
        .call_method1("cancel_listener", (instance.getattr("id")?,))
}

#[pyfunction]
fn forum_topics<'py>(
    py: Python<'py>,
    peer: &Bound<'py, PyAny>,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    if !peer.is_instance(
        &py.import("pyrogram.raw.types")?
            .getattr("InputPeerChannel")?,
    )? {
        return Ok(None);
    }
    // Layer 233 moved GetForumTopics from channels to messages.
    let options = PyDict::new(py);
    options.set_item("peer", peer)?;
    for key in ["offset_date", "offset_id", "offset_topic", "limit"] {
        options.set_item(key, 0)?;
    }
    Ok(Some(
        py.import("pyrogram.raw.functions.messages")?
            .getattr("GetForumTopics")?
            .call((), Some(&options))?,
    ))
}

#[pyfunction]
fn topic_reads<'py>(
    py: Python<'py>,
    peer: &Bound<'py, PyAny>,
    result: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyList>> {
    let reads = PyList::empty(py);
    let forum = py.import("pyrogram.raw.types")?.getattr("ForumTopic")?;
    let read = py
        .import("pyrogram.raw.functions.messages")?
        .getattr("ReadDiscussion")?;
    for topic in result.getattr("topics")?.try_iter()? {
        let topic = topic?;
        if topic.is_instance(&forum)? {
            let options = PyDict::new(py);
            options.set_item("peer", peer)?;
            options.set_item("msg_id", topic.getattr("id")?)?;
            options.set_item("read_max_id", topic.getattr("top_message")?)?;
            reads.append(read.call((), Some(&options))?)?;
        }
    }
    Ok(reads)
}

#[pyfunction(pass_module,signature=(instance,chat_id,max_id=0),text_signature="($module, self, chat_id, max_id=0)")]
fn read_chat_history<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    chat_id: &Bound<'py, PyAny>,
    max_id: i64,
) -> PyResult<Bound<'py, PyAny>> {
    module
        .getattr("glue")?
        .call_method1("read_forum_history", (module, instance, chat_id, max_id))
}

fn edit<'py>(
    _module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    native_name: &str,
    args: &Bound<'py, PyTuple>,
    options: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyAny>> {
    let original = instance.getattr(native_name)?;
    let client = instance.getattr("_client")?;
    let manager = instance
        .getattr("_pagermaid_message_api")
        .or_else(|_| client.getattr("_pagermaid_message_api"));
    let Ok(api) = manager else {
        let _ = options.call_method1("pop", ("no_reply", false))?;
        return original.call(args, Some(options));
    };
    api.call_method1("edit", (instance, original, args, options))
}

#[pyfunction(pass_module,signature=(instance,text=None,parse_mode=None,entities=None,link_preview_options=None,reply_markup=None,rich_message=None,no_reply=None),
    text_signature="($module, self, text=None, parse_mode=None, entities=None, link_preview_options=None, reply_markup=None, rich_message=None, no_reply=None)")]
#[allow(clippy::too_many_arguments)]
fn pyro_edit<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    text: Option<&Bound<'py, PyAny>>,
    parse_mode: Option<&Bound<'py, PyAny>>,
    entities: Option<&Bound<'py, PyAny>>,
    link_preview_options: Option<&Bound<'py, PyAny>>,
    reply_markup: Option<&Bound<'py, PyAny>>,
    rich_message: Option<&Bound<'py, PyAny>>,
    no_reply: Option<bool>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let options = PyDict::new(py);
    for (name, value) in [
        ("parse_mode", parse_mode),
        ("entities", entities),
        ("link_preview_options", link_preview_options),
        ("reply_markup", reply_markup),
        ("rich_message", rich_message),
    ] {
        if let Some(value) = value {
            options.set_item(name, value)?;
        }
    }
    if let Some(value) = no_reply {
        options.set_item("no_reply", value)?;
    }
    edit(
        module,
        instance,
        "oldedit_text",
        &PyTuple::new(
            py,
            [text.cloned().unwrap_or_else(|| py.None().into_bound(py))],
        )?,
        &options,
    )
}

#[pyfunction(pass_module,signature=(instance,*args,**kwargs),text_signature="($module, self, *args, **kwargs)")]
fn modify_edit<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    args: &Bound<'py, PyTuple>,
    kwargs: Option<&Bound<'py, PyDict>>,
) -> PyResult<Bound<'py, PyAny>> {
    edit(
        module,
        instance,
        "oldedit",
        args,
        &kwargs.cloned().unwrap_or_else(|| PyDict::new(module.py())),
    )
}

#[pyfunction]
fn deletion_failed(_error: &Bound<'_, PyAny>) -> bool {
    false
}

#[pyfunction(pass_module,signature=(instance,*args,**kwargs),text_signature="($module, self, *args, **kwargs)")]
fn modify_delete<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    args: &Bound<'py, PyTuple>,
    kwargs: Option<&Bound<'py, PyDict>>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    match instance.call_method("delete", args, kwargs) {
        Ok(pending) => module.getattr("helpers")?.call_method1(
            "then",
            (pending, py.None(), wrap_pyfunction!(deletion_failed, py)?),
        ),
        Err(e) if e.is_instance_of::<pyo3::exceptions::PyException>(py) => {
            Ok(false.into_pyobject(py)?.to_owned().into_any())
        }
        Err(e) => Err(e),
    }
}

fn originals(patches: &mut Extensions, target: &Bound<'_, PyAny>, names: &[&str]) -> PyResult<()> {
    for name in names {
        let old = format!("old{name}");
        if !target.hasattr(old.as_str())? {
            patches.set(target, &old, &target.getattr(*name)?)?;
        }
    }
    Ok(())
}

fn install(
    patches: &mut Extensions,
    module: &Bound<'_, PyModule>,
    types: &Bound<'_, PyAny>,
    modify: bool,
) -> PyResult<()> {
    let py = module.py();
    let client = types.getattr("OldClient")?;
    let message = types.getattr("OldMessage")?;
    originals(patches, &client, &["__init__"])?;
    let init = adapter(
        module,
        wrap_pyfunction!(initialize, module)?.as_any(),
        false,
    )?;
    // The binding function itself accepts (self, *args, **kwargs). CPython 3.13
    // otherwise unwraps it to the Rust builtin and rejects class inspection.
    init.delattr("__wrapped__")?;
    patches.set(&client, "__init__", &init)?;
    patches.set(
        &client,
        "get_dialogs_list",
        &forwarded(module, types, "Client", "get_dialogs_list", true)?,
    )?;
    for (name, asynchronous) in [("obtain_message", modify), ("delay_delete", true)] {
        patches.set(
            &message,
            name,
            &forwarded(module, types, "Message", name, asynchronous)?,
        )?;
    }
    originals(patches, &message, &["edit"])?;
    if modify {
        let priority = handler_list::module(module)?;
        module.setattr("HandlerList", priority.getattr("HandlerList")?)?;
        patches.handler_priority = Some(priority.unbind());
        patches.set(
            &message,
            "safe_delete",
            &adapter(
                module,
                wrap_pyfunction!(modify_delete, module)?.as_any(),
                true,
            )?,
        )?;
        patches.set(
            &message,
            "edit",
            &adapter(
                module,
                wrap_pyfunction!(modify_edit, module)?.as_any(),
                true,
            )?,
        )?;
        return Ok(());
    }
    message_handlers::install(patches, module)?;
    let sdk_errors = py.import("pyrogram.errors")?;
    let dispatcher = py.import("pyrogram.dispatcher")?.getattr("Dispatcher")?;
    originals(patches, &dispatcher, &["add_handler"])?;
    patches.set(
        &dispatcher,
        "_pagermaid_add_handler",
        &adapter(
            module,
            wrap_pyfunction!(dispatcher_add_handler, py)?.as_any(),
            false,
        )?,
    )?;
    patches.set(
        &dispatcher,
        "add_handler",
        &module.getattr("glue")?.getattr("add_handler")?,
    )?;
    if !dispatcher.hasattr("oldremove_all_handlers")? {
        let previous = dispatcher
            .getattr_opt("remove_all_handlers")?
            .unwrap_or_else(|| py.None().into_bound(py));
        patches.set(&dispatcher, "oldremove_all_handlers", &previous)?;
    }
    let clear = adapter(
        module,
        wrap_pyfunction!(crate::registration::remove_all_handlers, py)?.as_any(),
        false,
    )?;
    clear.setattr("__module__", "pyromod.listen.listen")?;
    clear.setattr("__qualname__", "Dispatcher.remove_all_handlers")?;
    clear.setattr("patchable", true)?;
    patches.set(&dispatcher, "remove_all_handlers", &clear)?;
    let cancelled = module.getattr("errors")?.getattr("ListenerCanceled")?;
    patches.set(sdk_errors.as_any(), "ListenerCanceled", &cancelled)?;
    patches.listener_cancelled = Some(cancelled.unbind());
    for (name, asynchronous) in [("safe_delete", true), ("obtain_user", false)] {
        patches.set(
            &message,
            name,
            &forwarded(module, types, "Message", name, asynchronous)?,
        )?;
    }
    originals(patches, &message, &["edit_text"])?;
    let edit = adapter(module, wrap_pyfunction!(pyro_edit, module)?.as_any(), true)?;
    patches.set(&message, "edit", &edit)?;
    patches.set(&message, "edit_text", &edit)?;
    for (name, async_) in [
        ("ask", true),
        ("listen", true),
        ("cancel_listener", false),
        ("conversation", false),
        ("cancel_all_listeners", false),
    ] {
        let method = forwarded(module, types, "Client", name, async_)?;
        patches.set(&client, name, &method)?;
        if name == "cancel_all_listeners" {
            patches.set(&client, "cancel_all_listener", &method)?;
        }
    }
    patches.set(
        &client,
        "clear_listener",
        &adapter(
            module,
            wrap_pyfunction!(clear_listener, module)?.as_any(),
            false,
        )?,
    )?;
    originals(patches, &client, &["read_chat_history"])?;
    patches.set(
        &client,
        "read_chat_history",
        &adapter(
            module,
            wrap_pyfunction!(read_chat_history, module)?.as_any(),
            true,
        )?,
    )?;
    for kind in ["Chat", "User"] {
        let cls = py.import("pyrogram.types")?.getattr(kind)?;
        for (name, method) in [
            ("ask", wrap_pyfunction!(chat_ask, py)?),
            ("listen", wrap_pyfunction!(chat_listen, py)?),
            ("cancel_listener", wrap_pyfunction!(chat_cancel, py)?),
        ] {
            patches.set(&cls, name, &adapter(module, method.as_any(), false)?)?;
        }
    }
    Ok(())
}

#[pyclass]
struct ClientBinding {
    patch: Py<Extensions>,
}

impl ClientBinding {
    fn bind(
        slf: &Bound<'_, Self>,
        target: &Bound<'_, PyAny>,
        name: &str,
        value: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let previous = target
            .getattr("__dict__")?
            .downcast::<PyDict>()?
            .get_item(name)?
            .map(Bound::unbind);
        target.setattr(name, value)?;
        slf.borrow().patch.borrow_mut(slf.py()).instances.push((
            slf.as_ptr() as usize,
            (
                target.clone().unbind(),
                name.to_owned(),
                previous,
                value.clone().unbind(),
            ),
        ));
        Ok(())
    }
}

#[pymethods]
impl ClientBinding {
    fn release(slf: &Bound<'_, Self>) -> PyResult<()> {
        let py = slf.py();
        let binding = slf.borrow();
        let mut patch = binding.patch.borrow_mut(py);
        for i in (0..patch.instances.len()).rev() {
            if patch.instances[i].0 != slf.as_ptr() as usize {
                continue;
            }
            let (_, (target, name, previous, installed)) = patch.instances.remove(i);
            // Splice an older lease out of its successor's restoration chain.
            if let Some((_, (_, _, next_previous, _))) = patch.instances[i..]
                .iter_mut()
                .find(|(_, (other, key, _, _))| other.is(&target) && *key == name)
            {
                if next_previous.as_ref().is_some_and(|v| v.is(&installed)) {
                    *next_previous = previous;
                }
            } else {
                let target = target.bind(py);
                let attrs = target.getattr("__dict__")?.downcast_into::<PyDict>()?;
                if attrs
                    .get_item(&name)?
                    .is_some_and(|v| v.is(installed.bind(py)))
                {
                    if let Some(previous) = previous {
                        attrs.set_item(&name, previous)?;
                    } else {
                        attrs.del_item(&name)?;
                    }
                }
            }
        }
        patch.users -= 1;
        if patch.users == 0 {
            patch.restore(py)?;
        }
        Ok(())
    }
}

pub(crate) fn attach(
    py: Python<'_>,
    dialect: Dialect,
    client: &Bound<'_, PyAny>,
    api: &Bound<'_, MessageApi>,
    views: &Bound<'_, PyDict>,
    shared: &Bound<'_, PyDict>,
    glue: &Bound<'_, PyModule>,
) -> PyResult<()> {
    let key = format!("_sdk_{}", dialect.name());
    if let Some(binding) = shared.get_item(&key)? {
        let binding = binding.downcast::<ClientBinding>()?.borrow();
        return binding.patch.borrow(py).expose(views);
    }
    let types = views
        .get_item("pagermaid.enums._client")?
        .ok_or_else(|| PyAttributeError::new_err("missing service SDK types"))?;
    let base = types.getattr("OldClient")?;
    let patch = if let Ok(existing) = base.getattr("_pagermaid_sdk_extensions") {
        let p = existing.downcast_into::<Extensions>()?;
        p.borrow_mut().users += 1;
        p
    } else {
        let module = PyModule::new(py, "_pagermaid_sdk_methods")?;
        module.setattr("modify", dialect == Dialect::Modify)?;
        module.setattr("glue", glue)?;
        module.setattr(
            "helpers",
            views
                .get_item("pagermaid.static")?
                .unwrap()
                .getattr("_async")?,
        )?;
        module.setattr("errors", views.get_item("pyromod.utils.errors")?.unwrap())?;
        if dialect == Dialect::Pyro {
            module.setattr(
                "BadRequest",
                py.import("pyrogram.errors")?.getattr("BadRequest")?,
            )?;
            module.add_function(wrap_pyfunction!(forum_topics, &module)?)?;
            module.add_function(wrap_pyfunction!(topic_reads, &module)?)?;
        }
        let p = Bound::new(
            py,
            Extensions {
                changes: Vec::new(),
                instances: Vec::new(),
                users: 1,
                handler_priority: None,
                pyro_handlers: None,
                listener_cancelled: None,
            },
        )?;
        let mut state = p.borrow_mut();
        if let Err(err) = install(&mut state, &module, &types, dialect == Dialect::Modify) {
            state.restore(py)?;
            return Err(err);
        }
        state.set(&base, "_pagermaid_sdk_extensions", p.as_any())?;
        drop(state);
        p
    };
    let binding = Bound::new(
        py,
        ClientBinding {
            patch: patch.clone().unbind(),
        },
    )?;
    shared.set_item(&key, &binding)?;
    patch.borrow().expose(views)?;
    let listen = views.get_item("pyromod.listen.listen")?.unwrap();
    let class_name = if dialect == Dialect::Pyro {
        "Client"
    } else {
        "TelegramClient"
    };
    let container = listen.getattr(class_name)?;
    for name in ["__init__", "get_dialogs_list"] {
        let method = base.getattr(name)?;
        method.setattr("patchable", true)?;
        container.setattr(name, method)?;
    }
    if dialect == Dialect::Pyro {
        let dispatcher = listen.getattr("Dispatcher")?;
        let native = py.import("pyrogram.dispatcher")?.getattr("Dispatcher")?;
        for name in ["add_handler", "remove_all_handlers"] {
            let method = native.getattr(name)?;
            method.setattr("patchable", true)?;
            dispatcher.setattr(name, method)?;
        }
    }
    for (name, value) in [
        ("_pagermaid_message_api", api.as_any()),
        ("_pagermaid_legacy_types", &types),
    ] {
        ClientBinding::bind(&binding, client, name, value)?;
    }
    Ok(())
}

pub(crate) fn leased_cancellation<'py>(
    client: &Bound<'py, PyAny>,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    let Some(value) = client.getattr_opt("_pagermaid_sdk_extensions")? else {
        return Ok(None);
    };
    let extensions = value.downcast::<Extensions>()?.borrow();
    Ok(extensions
        .listener_cancelled
        .as_ref()
        .map(|class| class.bind(client.py()).clone()))
}

pub(crate) fn bind_dispatcher_clear(
    shared: &Bound<'_, PyDict>,
    native: &Bound<'_, PyAny>,
    method: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let binding = shared
        .get_item("_sdk_pyro")?
        .unwrap()
        .downcast_into::<ClientBinding>()?;
    ClientBinding::bind(&binding, native, "remove_all_handlers", method)
}

pub(crate) fn release_pyro(shared: &Bound<'_, PyDict>) -> PyResult<()> {
    if let Some(binding) = shared.get_item("_sdk_pyro")? {
        binding.call_method0("release")?;
        shared.del_item("_sdk_pyro")?;
    }
    Ok(())
}

pub(crate) fn release(shared: &Bound<'_, PyDict>) -> PyResult<()> {
    for key in ["_sdk_pyro", "_sdk_modify"] {
        if let Some(binding) = shared.get_item(key)? {
            binding.call_method0("release")?;
            shared.del_item(key)?;
        }
    }
    Ok(())
}
