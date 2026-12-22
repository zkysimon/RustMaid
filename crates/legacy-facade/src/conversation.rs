//! Pyromod waits are owned by the SDK client, separate from command selection.
use pyo3::{
    exceptions::PyAttributeError,
    prelude::*,
    types::{PyDict, PyInt, PyString, PyTuple, PyType},
};

#[pyclass]
pub(crate) struct Dialogs {
    #[pyo3(get)]
    client: Py<PyAny>,
    #[pyo3(get)]
    timeout_error: Py<PyAny>,
    conflicts: Py<PyAny>,
    cancelled: Py<PyAny>,
    glue: Py<PyModule>,
    helpers: Py<PyAny>,
    conversation_type: Py<PyType>,
    previous: Py<PyDict>,
    installations: usize,
}

#[pyclass]
struct Wait {
    #[pyo3(get)]
    future: Py<PyAny>,
    filters: Option<Py<PyAny>>,
    claimed: bool,
    #[pyo3(get)]
    request: Option<Py<PyAny>>,
    request_id: Option<Py<PyAny>>,
    asking: bool,
    #[pyo3(get)]
    lock: Py<PyAny>,
    address: Py<PyAny>,
    owner: Py<PyAny>,
}

#[pymethods]
impl Wait {
    #[setter]
    fn set_request(&mut self, request: Bound<'_, PyAny>) -> PyResult<()> {
        self.request_id = Some(request.getattr("id")?.unbind());
        self.request = Some(request.unbind());
        Ok(())
    }

    fn __getitem__(&self, py: Python<'_>, key: &str) -> PyResult<Py<PyAny>> {
        Ok(match key {
            "future" => self.future.clone_ref(py),
            "address" => self.address.clone_ref(py),
            "owner" => self.owner.clone_ref(py),
            "filters" => self
                .filters
                .as_ref()
                .map_or_else(|| py.None(), |f| f.clone_ref(py)),
            "claimed" => self
                .claimed
                .into_pyobject(py)?
                .to_owned()
                .into_any()
                .unbind(),
            "lock" => self.lock.clone_ref(py),
            "sending" => (self.asking && self.request.is_none())
                .into_pyobject(py)?
                .to_owned()
                .into_any()
                .unbind(),
            "request_id" => match &self.request_id {
                Some(id) => id.clone_ref(py),
                None => py.None(),
            },
            _ => return Err(pyo3::exceptions::PyKeyError::new_err(key.to_owned())),
        })
    }

    fn __setitem__(&mut self, key: &str, value: bool) -> PyResult<()> {
        if key != "claimed" {
            return Err(pyo3::exceptions::PyKeyError::new_err(key.to_owned()));
        }
        self.claimed = value;
        Ok(())
    }

    #[pyo3(signature=(key, default=None))]
    fn get(&self, py: Python<'_>, key: &str, default: Option<Py<PyAny>>) -> PyResult<Py<PyAny>> {
        match self.__getitem__(py, key) {
            Err(err) if err.is_instance_of::<pyo3::exceptions::PyKeyError>(py) => {
                Ok(default.unwrap_or_else(|| py.None()))
            }
            value => value,
        }
    }
}

fn send_message<'py>(
    chat: &Bound<'py, PyAny>,
    text: &Bound<'py, PyAny>,
    args: &Bound<'py, PyTuple>,
    options: Option<&Bound<'py, PyDict>>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = chat.py();
    let bound = PyTuple::new(
        py,
        [
            PyString::new(py, "send_message").into_any(),
            chat.clone(),
            text.clone(),
        ]
        .into_iter()
        .chain(args.iter())
        .collect::<Vec<_>>(),
    )?;
    // Look up send_message only after the wait is registered, including for usernames.
    py.import("operator")?
        .getattr("methodcaller")?
        .call(bound, options)
}

#[pymethods]
impl Dialogs {
    fn detach(slf: &Bound<'_, Self>) -> PyResult<()> {
        slf.borrow_mut().installations -= 1;
        let dialogs = slf.borrow();
        if dialogs.installations > 0 {
            return Ok(());
        }
        let py = slf.py();
        dialogs.cancel_all_listeners(py)?;
        let dict = dialogs
            .client
            .bind(py)
            .getattr("__dict__")?
            .downcast_into::<PyDict>()?;
        for name in METHODS {
            if let Some(value) = dialogs.previous.bind(py).get_item(name)? {
                dict.set_item(name, value)?;
            } else if dict.contains(name)? {
                dict.del_item(name)?;
            }
        }
        Ok(())
    }

    #[getter]
    fn pending(&self, py: Python<'_>) -> PyResult<bool> {
        Ok(self.installations > 0 && !self.waits(py)?.is_empty())
    }

    #[pyo3(signature=(chat_id, filters=None, timeout=None))]
    fn listen<'py>(
        slf: Bound<'py, Self>,
        chat_id: &Bound<'py, PyAny>,
        filters: Option<&Bound<'py, PyAny>>,
        timeout: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        Self::receive(&slf, chat_id, filters, timeout, None, None)
    }

    #[pyo3(signature=(chat_id, text, filters=None, timeout=None, *args, **kwargs))]
    fn ask<'py>(
        slf: Bound<'py, Self>,
        chat_id: &Bound<'py, PyAny>,
        text: &Bound<'py, PyAny>,
        filters: Option<&Bound<'py, PyAny>>,
        timeout: Option<&Bound<'py, PyAny>>,
        args: &Bound<'py, PyTuple>,
        kwargs: Option<&Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let send = send_message(chat_id, text, args, kwargs)?;
        Self::receive(&slf, chat_id, filters, timeout, Some(send), None)
    }

    #[pyo3(signature=(chat_id, once_timeout=Python::with_gil(|py| 60_i64.into_pyobject(py).unwrap().into_any().unbind()), filters=None), text_signature="($self, chat_id, once_timeout=60, filters=None)")]
    fn conversation<'py>(
        &self,
        py: Python<'py>,
        chat_id: &Bound<'py, PyAny>,
        once_timeout: Py<PyAny>,
        filters: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.conversation_type.bind(py).call1((
            self.client.bind(py),
            chat_id,
            once_timeout,
            filters,
        ))
    }

    fn observe<'py>(
        slf: Bound<'py, Self>,
        message: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let store = slf.borrow();
        crate::sdk_methods::observe_wait(
            store.glue.bind(py),
            store.helpers.bind(py),
            store.client.bind(py),
            message,
        )
    }

    #[pyo3(signature=(chat, filters, asking, address, owner=None))]
    fn register<'py>(
        &self,
        py: Python<'py>,
        chat: &Bound<'py, PyAny>,
        filters: Option<&Bound<'py, PyAny>>,
        asking: bool,
        address: Py<PyAny>,
        owner: Option<Bound<'py, PyAny>>,
    ) -> PyResult<Py<Wait>> {
        let mut owner = owner.unwrap_or_else(|| py.None().into_bound(py));
        if !owner.is_none() {
            ensure_active(&owner)?;
        }
        let active = self
            .exclusive(py)?
            .get_item(chat)?
            .filter(|value| !value.is_none());
        if let Some(active) = &active {
            if owner.is_none()
                && self
                    .conversation_type
                    .bind(py)
                    .getattr("_scopes")?
                    .call_method0("get")?
                    .contains(active.getattr("_scope")?)?
            {
                owner = active.clone();
            }
        }
        let waits = self.waits(py)?;
        let previous = waits.get_item(chat)?;
        if active.is_some_and(|active| !active.is(&owner))
            || match previous {
                Some(previous) if !previous.is_none() => !previous
                    .get_item("future")?
                    .call_method0("done")?
                    .is_truthy()?,
                _ => false,
            }
        {
            return Err(PyErr::from_value(self.conflicts.bind(py).call0()?));
        }
        let future = py
            .import("asyncio")?
            .call_method0("get_running_loop")?
            .call_method0("create_future")?;
        if !owner.is_none() {
            owner.setattr("_chat_id", chat)?;
        }
        let wait = Py::new(
            py,
            Wait {
                future: future.unbind(),
                asking,
                address,
                owner: owner.unbind(),
                lock: py.import("asyncio")?.getattr("Lock")?.call0()?.unbind(),
                filters: filters.cloned().map(Bound::unbind),
                claimed: false,
                request: None,
                request_id: None,
            },
        )?;
        waits.set_item(chat, wait.bind(py))?;
        Ok(wait)
    }

    fn remove(
        &self,
        py: Python<'_>,
        chat: &Bound<'_, PyAny>,
        wait: &Bound<'_, Wait>,
    ) -> PyResult<()> {
        let future = wait.borrow().future.bind(py).clone();
        // Detach already removed the wait and restored the client's previous methods.
        if self.installations != 0 {
            self.client
                .bind(py)
                .call_method1("clear_listener", (chat, &future))?;
        }
        if !future.call_method0("done")?.is_truthy()? {
            future.call_method0("cancel")?;
        } else if !future.call_method0("cancelled")?.is_truthy()? {
            future.call_method0("exception")?;
        }
        Ok(())
    }

    fn cancel_listener(&self, py: Python<'_>, chat_id: &Bound<'_, PyAny>) -> PyResult<()> {
        let waits = self.waits(py)?;
        let mut key = chat_id.clone();
        if !chat_id.is_instance_of::<PyInt>() {
            for (id, item) in waits.iter() {
                if item.call_method1("get", ("address",))?.eq(chat_id)? {
                    key = id;
                    break;
                }
            }
        }
        if let Some(wait) = waits.get_item(&key)? {
            waits.del_item(key)?;
            if !wait.is_none() {
                let future = wait.get_item("future")?;
                if !future.call_method0("done")?.is_truthy()? {
                    future.call_method1("set_exception", (self.cancelled.bind(py).call0()?,))?;
                }
            }
        }
        Ok(())
    }

    fn clear_listener(
        &self,
        py: Python<'_>,
        chat_id: &Bound<'_, PyAny>,
        future: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let waits = self.waits(py)?;
        if let Some(wait) = waits.get_item(chat_id)?.filter(|wait| !wait.is_none()) {
            if wait.get_item("future")?.is(future) {
                waits.del_item(chat_id)?;
            }
        }
        Ok(())
    }

    fn cancel_all_listeners(&self, py: Python<'_>) -> PyResult<()> {
        for conv in self.exclusive(py)?.values() {
            conv.call_method0("cancel")?;
        }
        for key in self.waits(py)?.keys() {
            self.cancel_listener(py, &key)?;
        }
        Ok(())
    }
}

const CONVERSATION_MODULE: &str = "pyromod.utils.conversation";

impl Dialogs {
    fn new(
        client: &Bound<'_, PyAny>,
        class: &Bound<'_, PyType>,
        previous: Bound<'_, PyDict>,
    ) -> PyResult<Self> {
        let errors = class.getattr("_errors")?;
        Ok(Self {
            client: client.clone().unbind(),
            timeout_error: errors.getattr("TimeoutConversationError")?.unbind(),
            conflicts: errors.getattr("AlreadyInConversationError")?.unbind(),
            cancelled: errors.getattr("ListenerCanceled")?.unbind(),
            conversation_type: class.clone().unbind(),
            helpers: class.getattr("_handler_helpers")?.unbind(),
            glue: class
                .getattr("_glue")?
                .downcast_into::<PyModule>()?
                .unbind(),
            previous: previous.unbind(),
            installations: 1,
        })
    }

    fn waits<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        Ok(self.client.bind(py).getattr("listening")?.downcast_into()?)
    }

    fn exclusive<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        Ok(self
            .client
            .bind(py)
            .getattr("_mod_conversations")?
            .downcast_into()?)
    }

    fn receive<'py>(
        slf: &Bound<'py, Self>,
        chat: &Bound<'py, PyAny>,
        filters: Option<&Bound<'py, PyAny>>,
        timeout: Option<&Bound<'py, PyAny>>,
        send: Option<Bound<'py, PyAny>>,
        owner: Option<&Bound<'py, Conversation>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        slf.borrow()
            .glue
            .bind(slf.py())
            .call_method1("receive", (slf, chat, filters, timeout, send, owner))
    }
}

#[pyclass(
    subclass,
    name = "_Conversation",
    module = "pyromod.utils.conversation"
)]
struct Conversation;

#[pymethods]
impl Conversation {
    // The public subclass has the Python __init__ and a normal instance dictionary.
    #[new]
    #[pyo3(signature=(*_args, **_kwargs))]
    fn new(_args: &Bound<'_, PyTuple>, _kwargs: Option<&Bound<'_, PyDict>>) -> Self {
        Self
    }

    fn enter<'py>(slf: Bound<'py, Self>, chat: &Bound<'py, PyAny>) -> PyResult<Bound<'py, Self>> {
        let py = slf.py();
        slf.setattr("_chat_id", chat)?;
        let client = slf.getattr("_client")?;
        if !slf.getattr("_scope")?.is_none()
            || client.getattr("_mod_conversations")?.contains(chat)?
            || client.getattr("listening")?.contains(chat)?
        {
            let errors = slf.get_type().getattr("_errors")?;
            return Err(PyErr::from_value(
                errors.call_method0("AlreadyInConversationError")?,
            ));
        }
        let scope = py.import("builtins")?.call_method0("object")?;
        slf.setattr("_scope", &scope)?;
        let scopes = slf.get_type().getattr("_scopes")?;
        let current = scopes.call_method0("get")?.downcast_into::<PyTuple>()?;
        let updated = PyTuple::new(py, current.iter().chain([scope]).collect::<Vec<_>>())?;
        scopes.call_method1("set", (updated,))?;
        client.getattr("_mod_conversations")?.set_item(chat, &slf)?;
        slf.setattr("_cancelled", false)?;
        Ok(slf)
    }

    fn _leave(slf: &Bound<'_, Self>) -> PyResult<()> {
        // Removing this activation also works for nested or independently closing scopes.
        let scope = slf.getattr("_scope")?;
        let scopes = slf.get_type().getattr("_scopes")?;
        let current = scopes.call_method0("get")?.downcast_into::<PyTuple>()?;
        let remaining = PyTuple::new(
            slf.py(),
            current
                .iter()
                .filter(|item| !item.is(&scope))
                .collect::<Vec<_>>(),
        )?;
        scopes.call_method1("set", (remaining,))?;
        slf.setattr("_scope", slf.py().None())
    }

    #[pyo3(signature=(filters=None, timeout=None))]
    fn _listen<'py>(
        slf: &Bound<'py, Self>,
        filters: Option<&Bound<'py, PyAny>>,
        timeout: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        Self::receive(slf, &slf.getattr("_chat_id")?, filters, timeout, None)
    }

    #[pyo3(signature=(text, filters=None, timeout=None, *args, **kwargs))]
    fn _ask<'py>(
        slf: &Bound<'py, Self>,
        text: &Bound<'py, PyAny>,
        filters: Option<&Bound<'py, PyAny>>,
        timeout: Option<&Bound<'py, PyAny>>,
        args: &Bound<'py, PyTuple>,
        kwargs: Option<&Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let chat = slf.getattr("_chat_id")?;
        let send = send_message(&chat, text, args, kwargs)?;
        Self::receive(slf, &chat, filters, timeout, Some(send))
    }

    fn __getattr__<'py>(slf: &Bound<'py, Self>, name: &str) -> PyResult<Bound<'py, PyAny>> {
        if !name.starts_with("send_") {
            return Err(PyAttributeError::new_err(name.to_owned()));
        }
        ensure_active(slf)?;
        slf.py().import("functools")?.call_method1(
            "partial",
            (
                slf.getattr("_client")?.getattr(name)?,
                slf.getattr("_chat_id")?,
            ),
        )
    }
}

impl Conversation {
    fn receive<'py>(
        slf: &Bound<'py, Self>,
        chat: &Bound<'py, PyAny>,
        filters: Option<&Bound<'py, PyAny>>,
        timeout: Option<&Bound<'py, PyAny>>,
        send: Option<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let client = slf.getattr("_client")?;
        let dialogs = match attached(&client)? {
            Some(dialogs) => dialogs,
            // Direct construction also accepts a pyromod-compatible client with
            // its own listener dictionaries and clear_listener/cancel_listener.
            None => Bound::new(py, Dialogs::new(&client, &slf.get_type(), PyDict::new(py))?)?,
        };
        let filters = match filters {
            Some(value) => value.clone(),
            None => slf.getattr("_filters")?,
        };
        let timeout = match timeout {
            Some(value) => value.clone(),
            None => slf.getattr("_once_timeout")?,
        };
        Dialogs::receive(
            &dialogs,
            chat,
            Some(&filters),
            Some(&timeout),
            send,
            Some(slf),
        )
    }
}

#[pyfunction(name = "_ensure_active")]
fn ensure_active(owner: &Bound<'_, PyAny>) -> PyResult<()> {
    if owner.getattr("_cancelled")?.is_truthy()? {
        return Err(PyErr::from_value(
            owner
                .py()
                .import("asyncio")?
                .call_method1("CancelledError", ("The conversation was cancelled before",))?,
        ));
    }
    Ok(())
}

#[pyfunction(text_signature = "(self)")]
fn cancel(owner: &Bound<'_, PyAny>) -> PyResult<()> {
    owner.setattr("_cancelled", true)?;
    let client = owner.getattr("_client")?;
    let chat = owner.getattr("_chat_id")?;
    let conversations = client.getattr("_mod_conversations")?;
    if conversations.call_method1("get", (&chat,))?.is(owner) {
        conversations.del_item(&chat)?;
    }
    let listener = client.getattr("listening")?.call_method1("get", (&chat,))?;
    if !listener.is_none() && listener.call_method1("get", ("owner",))?.is(owner) {
        client.call_method1("cancel_listener", (&chat,))?;
    }
    Ok(())
}

#[pyfunction(signature=(owner, message=None), text_signature="(self, message=None)")]
fn mark_as_read<'py>(
    owner: &Bound<'py, PyAny>,
    message: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = owner.py();
    let read = owner.getattr("_client")?.getattr("read_chat_history")?;
    let chat = owner.getattr("_chat_id")?;
    let options = PyDict::new(py);
    let id = match message {
        Some(message) if message.is_truthy()? => message.getattr("id")?,
        _ => 0_i64.into_pyobject(py)?.into_any(),
    };
    options.set_item("max_id", id)?;
    read.call((chat,), Some(&options))
}

fn attached<'py>(client: &Bound<'py, PyAny>) -> PyResult<Option<Bound<'py, Dialogs>>> {
    match client.getattr("_pagermaid_dialogs") {
        Ok(value) => Ok(value.downcast_into::<Dialogs>().ok()),
        Err(error) if error.is_instance_of::<PyAttributeError>(client.py()) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) fn bound_type<'py>(client: &Bound<'py, PyAny>) -> PyResult<Option<Bound<'py, PyType>>> {
    Ok(attached(client)?.map(|store| store.borrow().conversation_type.bind(client.py()).clone()))
}

pub(crate) fn conversation_type<'py>(
    client: &Bound<'py, PyAny>,
    errors: &Bound<'py, PyAny>,
    glue: &Bound<'py, PyModule>,
    helpers: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyType>> {
    let py = client.py();
    if let Some(class) = bound_type(client)? {
        return Ok(class);
    }
    let module = errors.downcast::<PyModule>()?;
    if let Some(class) = module.dict().get_item("_conversation_type")? {
        return Ok(class.downcast_into()?);
    }

    let attrs = PyDict::new(py);
    attrs.set_item("__module__", CONVERSATION_MODULE)?;
    attrs.set_item("_errors", errors)?;
    attrs.set_item("_glue", glue)?;
    attrs.set_item("_handler_helpers", helpers)?;
    let default = PyDict::new(py);
    default.set_item("default", PyTuple::empty(py))?;
    let scopes = py
        .import("contextvars")?
        .getattr("ContextVar")?
        .call(("pyromod_conversation_scopes",), Some(&default))?;
    attrs.set_item("_scopes", scopes)?;
    let adapter = glue.getattr("Conversation")?;
    for name in ["__init__", "__aenter__", "__aexit__"] {
        let method = adapter.getattr(name)?;
        method.setattr("__module__", CONVERSATION_MODULE)?;
        attrs.set_item(name, method)?;
    }
    glue.add_function(wrap_pyfunction!(ensure_active, glue)?)?;
    // These methods check cancellation on call. Other send_* names still use __getattr__.
    for name in [
        "get_response",
        "ask",
        "send_message",
        "send_media_group",
        "send_photo",
        "send_document",
        "send_sticker",
        "send_video",
        "send_voice",
    ] {
        let method = if name.starts_with("send_") {
            let send = glue.call_method1("_send_method", (name,))?;
            send.setattr("__name__", name)?;
            send.setattr("__qualname__", format!("Conversation.{name}"))?;
            send
        } else {
            adapter.getattr(name)?
        };
        method.setattr("__module__", CONVERSATION_MODULE)?;
        attrs.set_item(name, glue.call_method1("_checks_cancelled", (method,))?)?;
    }
    for (name, function) in [
        ("cancel", wrap_pyfunction!(cancel, py)?),
        ("mark_as_read", wrap_pyfunction!(mark_as_read, py)?),
    ] {
        let method = helpers.call_method1("method_adapter", (function,))?;
        method.setattr("__module__", CONVERSATION_MODULE)?;
        method.setattr("__qualname__", format!("Conversation.{name}"))?;
        attrs.set_item(name, method)?;
    }
    let class = py
        .import("builtins")?
        .call_method1(
            "type",
            ("Conversation", (py.get_type::<Conversation>(),), attrs),
        )?
        .downcast_into::<PyType>()?;
    module.setattr("_conversation_type", &class)?;
    Ok(class)
}

const METHODS: &[&str] = &[
    "_pagermaid_dialogs",
    "listening",
    "_mod_conversations",
    "using_mod",
    "clear_listener",
    "listen",
    "ask",
    "conversation",
    "cancel_listener",
    "cancel_all_listeners",
    "cancel_all_listener",
];

pub(crate) fn attach(
    py: Python<'_>,
    client: &Bound<'_, PyAny>,
    shared: &Bound<'_, PyDict>,
    errors: &Bound<'_, PyAny>,
    glue: &Bound<'_, PyModule>,
    helpers: &Bound<'_, PyAny>,
) -> PyResult<()> {
    if shared.contains("_dialogs")? {
        return Ok(());
    }
    if let Some(existing) = attached(client)? {
        existing.borrow_mut().installations += 1;
        return shared.set_item("_dialogs", existing);
    }
    let class = conversation_type(client, errors, glue, helpers)?;
    let previous = PyDict::new(py);
    let attrs = client.getattr("__dict__")?.downcast_into::<PyDict>()?;
    for name in METHODS {
        if let Some(value) = attrs.get_item(name)? {
            previous.set_item(name, value)?;
        }
    }
    let dialogs = Bound::new(py, Dialogs::new(client, &class, previous)?)?;
    shared.set_item("_dialogs", &dialogs)?;
    client.setattr("_pagermaid_dialogs", &dialogs)?;
    client.setattr("listening", PyDict::new(py))?;
    client.setattr("_mod_conversations", PyDict::new(py))?;
    client.setattr("using_mod", true)?;
    for method in ["listen", "ask"] {
        client.setattr(
            method,
            helpers.call_method1("coroutine", (dialogs.getattr(method)?,))?,
        )?;
    }
    for method in [
        "clear_listener",
        "conversation",
        "cancel_listener",
        "cancel_all_listeners",
    ] {
        client.setattr(method, dialogs.getattr(method)?)?;
    }
    client.setattr(
        "cancel_all_listener",
        dialogs.getattr("cancel_all_listeners")?,
    )?;
    Ok(())
}
