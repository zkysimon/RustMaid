//! Extend only client-bound SDK message instances handed to plugins.
use crate::dialect::Dialect;
use pyo3::{
    prelude::*,
    types::{PyBool, PyDict, PyTuple},
};

#[pyclass]
pub(crate) struct MessageApi {
    modify: bool,
    event_type: Py<PyAny>,
    sudo_list: Py<PyAny>,
    pub(crate) helpers: Py<PyAny>,
    #[pyo3(get)]
    author_required: Py<PyAny>,
}

pub(crate) fn new(
    py: Python<'_>,
    dialect: Dialect,
    views: &Bound<'_, PyDict>,
) -> PyResult<Py<MessageApi>> {
    let modify = dialect == Dialect::Modify;
    let (event_type, error) = if modify {
        (
            py.import("telethon.events")?
                .getattr("NewMessage")?
                .getattr("Event")?,
            py.import("telethon.errors")?
                .getattr("MessageAuthorRequiredError")?,
        )
    } else {
        (
            py.import("pyrogram.types")?.getattr("Message")?,
            py.import("pyrogram.errors")?
                .getattr("MessageAuthorRequired")?,
        )
    };
    let helpers = views
        .get_item("pagermaid.static")?
        .unwrap()
        .getattr("_async")?;
    Py::new(
        py,
        MessageApi {
            modify,
            event_type: event_type.unbind(),
            sudo_list: views
                .get_item("pagermaid.dependence")?
                .unwrap()
                .getattr("get_sudo_list")?
                .unbind(),
            helpers: helpers.unbind(),
            author_required: error.unbind(),
        },
    )
}

fn nonempty_attribute<'py>(
    obj: &Bound<'py, PyAny>,
    name: &str,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    if !obj.hasattr(name)? {
        return Ok(None);
    }
    let v = obj.getattr(name)?;
    if v.is_truthy()? {
        Ok(Some(v))
    } else {
        Ok(None)
    }
}

impl MessageApi {
    fn sudo(&self, message: &Bound<'_, PyAny>) -> PyResult<bool> {
        if nonempty_attribute(message, "_pagermaid_sudo")?.is_some() {
            return Ok(true);
        }
        let (chat, sender) = if self.modify {
            if nonempty_attribute(message, "out")?.is_some() {
                return Ok(false);
            }
            (message.getattr("chat_id")?, message.getattr("sender_id")?)
        } else {
            if nonempty_attribute(message, "outgoing")?.is_some() {
                return Ok(false);
            }
            let chat = message.getattr("chat")?;
            let user = message.getattr("from_user")?;
            if !user.is_none() && nonempty_attribute(&user, "is_self")?.is_some() {
                return Ok(false);
            }
            let sender = if !user.is_none() {
                user.getattr("id")?
            } else if let Some(peer) = nonempty_attribute(message, "sender_chat")? {
                peer.getattr("id")?
            } else if !chat.is_none() && chat.getattr("type")?.getattr("value")?.eq("private")? {
                return Ok(false);
            } else {
                message.py().None().into_bound(message.py())
            };
            if chat.is_none() {
                return Ok(false);
            }
            (chat.getattr("id")?, sender)
        };
        let users = self.sudo_list.bind(message.py()).call0()?;
        Ok(users.contains(sender)? || users.contains(chat)?)
    }

    pub fn prepare(slf: &Bound<'_, Self>, event: &Bound<'_, PyAny>) -> PyResult<()> {
        let py = slf.py();
        if !event.is_instance(slf.borrow().event_type.bind(py))? {
            return Ok(());
        }
        let target = if slf.borrow().modify {
            event.getattr("message")?
        } else {
            event.clone()
        };
        Self::attach(slf, &target)
    }

    fn attach(slf: &Bound<'_, Self>, target: &Bound<'_, PyAny>) -> PyResult<()> {
        if !slf.borrow().modify {
            let client = target.getattr("_client")?;
            if !client.is_none() {
                for name in ["chat", "from_user"] {
                    if let Some(peer) = nonempty_attribute(target, name)? {
                        if peer.getattr("_client")?.is_none() {
                            peer.setattr("_client", &client)?;
                        }
                    }
                }
            }
        }
        target.setattr("_pagermaid_message_api", slf)?;
        Ok(())
    }
}

#[pymethods]
impl MessageApi {
    fn __traverse__(&self, visit: pyo3::PyVisit<'_>) -> Result<(), pyo3::PyTraverseError> {
        visit.call(&self.event_type)?;
        visit.call(&self.sudo_list)?;
        visit.call(&self.helpers)?;
        visit.call(&self.author_required)?;
        Ok(())
    }

    fn edit<'py>(
        slf: &Bound<'py, Self>,
        message: &Bound<'py, PyAny>,
        native: &Bound<'py, PyAny>,
        args: &Bound<'py, PyTuple>,
        options: &Bound<'py, PyDict>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let api = slf.borrow();
        let helpers = api.helpers.bind(py);
        let partial = py.import("functools")?.getattr("partial")?;
        let no_reply = options
            .call_method1("pop", ("no_reply", false))?
            .is_truthy()?;
        let result = partial.call1((slf.getattr("result")?, message))?;
        let pending = if let Some(file) = api.attachment(py, message, args, options)? {
            file
        } else if api.sudo(message)? {
            if no_reply {
                return helpers.call_method1("resolve", (message,));
            }
            api.reply(message, args, options)?
        } else {
            let retry =
                partial.call1((slf.getattr("edit_error")?, message, args, options, no_reply))?;
            match native.call(args, Some(options)) {
                Ok(task) => helpers.call_method1("then", (task, py.None(), retry))?,
                Err(error) => retry.call1((error.value(py),))?,
            }
        };
        helpers.call_method1("then", (pending, result))
    }

    fn edit_error<'py>(
        &self,
        message: &Bound<'py, PyAny>,
        args: &Bound<'py, PyTuple>,
        options: &Bound<'py, PyDict>,
        no_reply: bool,
        error: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        if !error.is_instance(self.author_required.bind(message.py()))? {
            return Err(PyErr::from_value(error.clone()));
        }
        if no_reply {
            return Ok(message.clone());
        }
        self.reply(message, args, options)
    }

    fn attachment<'py>(
        &self,
        py: Python<'py>,
        message: &Bound<'py, PyAny>,
        args: &Bound<'py, PyTuple>,
        options: &Bound<'py, PyDict>,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        let text = if args.is_empty() {
            options.get_item(if self.modify { "message" } else { "text" })?
        } else {
            Some(args.get_item(0)?)
        };
        let Some(text) = text else {
            return Ok(None);
        };
        if !text.is_instance_of::<pyo3::types::PyString>() || text.len()? < 4096 {
            return Ok(None);
        }
        let file = py
            .import("io")?
            .call_method1("BytesIO", (text.call_method1("encode", ("utf-8",))?,))?;
        file.setattr("name", "output.log")?;
        let kwargs = PyDict::new(py);
        let client = message.getattr("_client")?;
        let task = if self.modify {
            kwargs.set_item("reply_to", message.getattr("id")?)?;
            client.call_method(
                "send_file",
                (message.getattr("chat_id")?, file),
                Some(&kwargs),
            )?
        } else {
            let reply = PyDict::new(py);
            reply.set_item("message_id", message.getattr("id")?)?;
            kwargs.set_item(
                "reply_parameters",
                py.import("pyrogram.types")?
                    .getattr("ReplyParameters")?
                    .call((), Some(&reply))?,
            )?;
            client.call_method(
                "send_document",
                (message.getattr("chat")?.getattr("id")?, file),
                Some(&kwargs),
            )?
        };
        Ok(Some(task))
    }

    fn reply<'py>(
        &self,
        message: &Bound<'py, PyAny>,
        args: &Bound<'py, PyTuple>,
        options: &Bound<'py, PyDict>,
    ) -> PyResult<Bound<'py, PyAny>> {
        if self.modify {
            let reply =
                nonempty_attribute(message, "reply_to_msg_id")?.unwrap_or(message.getattr("id")?);
            options.set_item("reply_to", reply)?;
            if !options.contains("link_preview")? {
                options.set_item("link_preview", message.getattr("web_preview")?.is_truthy()?)?;
            }
            if !options.contains("buttons")? {
                options.set_item("buttons", message.getattr("reply_markup")?)?;
            }
            let all = PyTuple::new(
                message.py(),
                std::iter::once(message.getattr("chat_id")?)
                    .chain(args.iter())
                    .collect::<Vec<_>>(),
            )?;
            return message
                .getattr("_client")?
                .call_method("send_message", all, Some(options));
        }
        // Native reply_text has no rich_message option.
        options.call_method1("pop", ("rich_message", message.py().None()))?;
        let target =
            nonempty_attribute(message, "reply_to_message")?.unwrap_or_else(|| message.clone());
        target.call_method("reply", args, Some(options))
    }

    fn result<'py>(
        slf: Bound<'py, Self>,
        message: &Bound<'py, PyAny>,
        result: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        if result.is_none() || result.is_instance_of::<PyBool>() {
            return Ok(message.clone());
        }
        for field in ["arguments", "parameter"] {
            if let Ok(value) = message.getattr(field) {
                result.setattr(field, value)?;
            }
        }
        // Only attach to real messages, never an SDK sentinel or peer.
        let ty = if slf.borrow().modify {
            slf.py().import("telethon.tl.patched")?.getattr("Message")?
        } else {
            slf.borrow().event_type.bind(slf.py()).clone()
        };
        if result.is_instance(&ty)? {
            Self::attach(&slf, result)?;
        }
        Ok(result.clone())
    }
}
