//! SDK restart hooks have no chat dispatch packet. Keep their SDK I/O on the
//! calling asyncio task and share the parent's verified TL edit construction.
use std::sync::OnceLock;

use grammers_tl_types::{enums as e, Cursor, Deserializable, Serializable};
use pagermaid_services::{restart::Receipt, Services};
use pagermaid_user_commands::{RestartBody, RestartDialog};
use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyBytes, PyDict},
};

use crate::{
    managers::service_error,
    messaging::{chat, optional},
};

#[pyclass]
pub(super) struct MessageReceipt {
    pub(super) db: Services,
    pub(super) row: Receipt,
    pub(super) account: i64,
    pub(super) modify: bool,
    pub(super) from_self: Py<PyAny>,
    pub(super) glue: Py<PyAny>,
    pub(super) client: Py<PyAny>,
    pub(super) dialog: OnceLock<RestartDialog>,
    pub(super) prepared: OnceLock<Vec<u8>>,
}

impl MessageReceipt {
    fn dialog(&self) -> PyResult<&RestartDialog> {
        self.dialog
            .get()
            .ok_or_else(|| PyValueError::new_err("unresolved restart peer"))
    }

    fn decode_scalar<T: Deserializable>(&self, object: &Bound<'_, PyAny>) -> PyResult<T> {
        let encoded = object.call_method0(if self.modify { "__bytes__" } else { "write" })?;
        let bytes = encoded.downcast::<PyBytes>()?.as_bytes();
        let mut cursor = Cursor::from_slice(bytes);
        let result =
            T::deserialize(&mut cursor).map_err(|e| PyValueError::new_err(e.to_string()))?;
        if cursor.pos() != bytes.len() {
            return Err(PyValueError::new_err("trailing restart TL data"));
        }
        Ok(result)
    }

    fn sdk_request<'py>(&self, py: Python<'py>, bytes: &[u8]) -> PyResult<Bound<'py, PyAny>> {
        let data = PyBytes::new(py, bytes);
        if self.modify {
            py.import("telethon.extensions")?
                .call_method1("BinaryReader", (data,))?
                .call_method0("tgread_object")
        } else {
            let stream = py.import("io")?.call_method1("BytesIO", (data,))?;
            py.import("pyrogram.raw.core.tl_object")?
                .getattr("TLObject")?
                .call_method1("read", (stream,))
        }
    }

    fn after<'py>(
        slf: &Bound<'py, Self>,
        pending: Bound<'py, PyAny>,
        method: &str,
        argument: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let mut callback = slf.getattr(method)?;
        if let Some(arg) = argument {
            callback = py
                .import("functools")?
                .call_method1("partial", (callback, arg))?;
        }
        slf.borrow()
            .glue
            .bind(py)
            .call_method1("then", (pending, callback))
    }

    fn confirm(&self) -> PyResult<()> {
        self.db
            .confirm_restart(&self.row.target, false)
            .map_err(service_error)
    }

    fn prepare<'py>(
        slf: &Bound<'py, Self>,
        raw: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let receipt = slf.borrow();
        // Do not reserialize whole received SDK messages. Pyrogram's encoder
        // can write an unflagged empty vector for absent optional fields.
        let mut entities = Vec::new();
        if let Some(original) = optional(raw, "entities")? {
            for entity in original.try_iter()? {
                entities.push(receipt.decode_scalar(&entity?)?);
            }
        }
        let caption = match optional(raw, "media")? {
            Some(media) => !matches!(
                media.get_type().name()?.to_str()?,
                "MessageMediaEmpty" | "MessageMediaWebPage" | "MessageMediaGame"
            ),
            None => false,
        };
        let source = RestartBody {
            id: raw.getattr("id")?.extract()?,
            peer: receipt.decode_scalar(&raw.getattr("peer_id")?)?,
            text: raw.getattr("message")?.extract()?,
            caption,
            invert_media: raw.getattr("invert_media")?.is_truthy()?,
            entities,
        };
        let Some(edit) = receipt.dialog()?.edit(source).map_err(service_error)? else {
            receipt.confirm()?;
            return Ok(py.None().into_bound(py));
        };
        if receipt.prepared.set(edit.to_bytes()).is_err() {
            return Err(PyValueError::new_err("restart edit already prepared"));
        }
        let client = receipt.client.bind(py);
        let me = match optional(client, "me")? {
            Some(me) => me,
            None => client.call_method0("get_me")?,
        };
        Self::after(slf, me, "send_edit", None)
    }

    fn pyro_message<'py>(
        slf: &Bound<'py, Self>,
        raw: &Bound<'py, PyAny>,
        sender: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let receipt = slf.borrow();
        // Preserve Pyro's original from_self(outgoing || from_user.is_self) check.
        // Only the fetched message's out flag and a matching SDK user go into it.
        let fields = PyDict::new(py);
        let types = py.import("pyrogram.types")?;
        let chat = PyDict::new(py);
        chat.set_item("id", receipt.row.target.cid)?;
        fields.set_item("id", raw.getattr("id")?)?;
        fields.set_item("chat", types.getattr("Chat")?.call((), Some(&chat))?)?;
        fields.set_item("outgoing", raw.getattr("out")?)?;
        fields.set_item("from_user", sender)?;
        fields.set_item("raw", raw)?;
        let envelope = types.getattr("Message")?.call((), Some(&fields))?;
        if !receipt.from_self.bind(py).call1((envelope,))?.is_truthy()? {
            return Err(PyValueError::new_err(
                "restart message belongs to another sender",
            ));
        }
        Self::prepare(slf, raw)
    }

    fn matches(&self, raw: &Bound<'_, PyAny>) -> PyResult<bool> {
        let id = raw.getattr("id")?.extract()?;
        let peer = self.decode_scalar(&raw.getattr("peer_id")?)?;
        Ok(self.dialog()?.matches(id, &peer))
    }

    fn pyro_sender_is_owner(&self, raw: &Bound<'_, PyAny>) -> PyResult<bool> {
        let sender = match optional(raw, "from_id")? {
            Some(sender) => sender,
            None => raw.getattr("peer_id")?,
        };
        Ok(matches!(self.decode_scalar(&sender)?, e::Peer::User(u) if u.user_id == self.account))
    }
}

#[pymethods]
impl MessageReceipt {
    fn deliver<'py>(
        slf: &Bound<'py, Self>,
        _previous: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let receipt = slf.borrow();
        let method = if receipt.modify {
            "get_input_entity"
        } else {
            "resolve_peer"
        };
        let peer = receipt
            .client
            .bind(slf.py())
            .call_method1(method, (receipt.row.target.cid,))?;
        Self::after(slf, peer, "on_peer", None)
    }

    fn on_peer<'py>(
        slf: &Bound<'py, Self>,
        peer: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let receipt = slf.borrow();
        let dialog =
            RestartDialog::new(receipt.account, &receipt.row, receipt.decode_scalar(peer)?)
                .map_err(service_error)?;
        if receipt.dialog.set(dialog).is_err() {
            return Err(PyValueError::new_err("restart peer already resolved"));
        }
        let client = receipt.client.bind(py);
        if receipt.modify {
            let kw = PyDict::new(py);
            kw.set_item("ids", receipt.row.target.mid)?;
            let read = client.call_method("get_messages", (receipt.row.target.cid,), Some(&kw))?;
            Self::after(slf, read, "on_modify_message", None)
        } else {
            // The pinned Pyro reader mistakes an eight-byte boxed InputMessageID
            // in a one-element vector for an integer. Construct that vector explicitly.
            let id_fields = PyDict::new(py);
            id_fields.set_item("id", receipt.row.target.mid)?;
            let id = py
                .import("pyrogram.raw.types")?
                .getattr("InputMessageID")?
                .call((), Some(&id_fields))?;
            let fields = PyDict::new(py);
            fields.set_item("id", vec![id])?;
            let module = match receipt.dialog()?.input_channel() {
                Some(channel) => {
                    fields.set_item("channel", receipt.sdk_request(py, &channel.to_bytes())?)?;
                    "pyrogram.raw.functions.channels"
                }
                None => "pyrogram.raw.functions.messages",
            };
            let request = py
                .import(module)?
                .getattr("GetMessages")?
                .call((), Some(&fields))?;
            Self::after(
                slf,
                client.call_method1("invoke", (request,))?,
                "on_pyro_page",
                None,
            )
        }
    }

    fn on_modify_message<'py>(
        slf: &Bound<'py, Self>,
        message: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let receipt = slf.borrow();
        if message.is_none()
            || !chat(message, true)?.eq(receipt.row.target.cid)?
            || !message.getattr("id")?.eq(receipt.row.target.mid)?
            || !receipt
                .from_self
                .bind(slf.py())
                .call1((message,))?
                .is_truthy()?
        {
            return Err(PyValueError::new_err(
                "restart message is unavailable or belongs to another sender",
            ));
        }
        Self::prepare(slf, message)
    }

    fn on_pyro_page<'py>(
        slf: &Bound<'py, Self>,
        page: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let receipt = slf.borrow();
        let types = py.import("pyrogram.raw.types")?;
        let user_type = types.getattr("User")?;
        let message_type = types.getattr("Message")?;
        for raw in page.getattr("messages")?.try_iter()? {
            let raw = raw?;
            if !raw.is_instance(&message_type)? || !raw.getattr("id")?.eq(receipt.row.target.mid)? {
                continue;
            }
            if !receipt.matches(&raw)? {
                continue;
            }
            if raw.getattr("out")?.is_truthy()? || !receipt.pyro_sender_is_owner(&raw)? {
                return Self::pyro_message(slf, &raw, None);
            }
            for user in page.getattr("users")?.try_iter()? {
                let user = user?;
                if user.is_instance(&user_type)? && user.getattr("id")?.eq(receipt.account)? {
                    let fields = PyDict::new(py);
                    fields.set_item("id", receipt.account)?;
                    fields.set_item("is_self", user.getattr("is_self")?)?;
                    let sender = py
                        .import("pyrogram.types")?
                        .getattr("User")?
                        .call((), Some(&fields))?;
                    return Self::pyro_message(slf, &raw, Some(&sender));
                }
            }
            // A page may omit the account user. Bind that proof to this same
            // message before either a no-op acknowledgement or an edit.
            let me = receipt.client.bind(py).call_method0("get_me")?;
            return Self::after(slf, me, "on_pyro_owner", Some(&raw));
        }
        Err(PyValueError::new_err("restart message is unavailable"))
    }

    fn on_pyro_owner<'py>(
        slf: &Bound<'py, Self>,
        raw: &Bound<'py, PyAny>,
        me: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let receipt = slf.borrow();
        if !me.getattr("id")?.eq(receipt.account)? {
            return Err(PyValueError::new_err("restart account changed"));
        }
        if !receipt.matches(raw)? || !receipt.pyro_sender_is_owner(raw)? {
            return Err(PyValueError::new_err("restart sender changed"));
        }
        Self::pyro_message(slf, raw, Some(me))
    }

    fn send_edit<'py>(
        slf: &Bound<'py, Self>,
        me: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let receipt = slf.borrow();
        if !me.getattr("id")?.eq(receipt.account)? {
            return Err(PyValueError::new_err(
                "restart edit belongs to another account",
            ));
        }
        let bytes = receipt
            .prepared
            .get()
            .ok_or_else(|| PyValueError::new_err("unverified restart edit"))?;
        let request = receipt.sdk_request(slf.py(), bytes)?;
        let client = receipt.client.bind(slf.py());
        let write = if receipt.modify {
            client.call1((request,))?
        } else {
            client.call_method1("invoke", (request,))?
        };
        receipt.glue.bind(slf.py()).call_method1(
            "then",
            (
                write,
                slf.getattr("on_edited")?,
                slf.getattr("edit_failed")?,
            ),
        )
    }

    fn edit_failed(&self, error: &Bound<'_, PyAny>) -> PyResult<()> {
        let (module, name) = if self.modify {
            ("telethon.errors", "MessageNotModifiedError")
        } else {
            ("pyrogram.errors", "MessageNotModified")
        };
        if error.is_instance(&error.py().import(module)?.getattr(name)?)? {
            return self.confirm();
        }
        Err(PyErr::from_value(error.clone()))
    }

    fn on_edited(&self, response: &Bound<'_, PyAny>) -> PyResult<()> {
        let module = if self.modify {
            "telethon.tl.types"
        } else {
            "pyrogram.raw.types"
        };
        let types = response.py().import(module)?;
        let edit = types.getattr("UpdateEditMessage")?;
        let channel_edit = types.getattr("UpdateEditChannelMessage")?;
        let confirms = |update: &Bound<'_, PyAny>| -> PyResult<bool> {
            if update.is_instance(&edit)? || update.is_instance(&channel_edit)? {
                return self.matches(&update.getattr("message")?);
            }
            Ok(false)
        };
        let mut confirmed = false;
        if response.is_instance(&types.getattr("UpdateShort")?)? {
            confirmed = confirms(&response.getattr("update")?)?;
        } else if response.is_instance(&types.getattr("Updates")?)?
            || response.is_instance(&types.getattr("UpdatesCombined")?)?
        {
            for update in response.getattr("updates")?.try_iter()? {
                if confirms(&update?)? {
                    confirmed = true;
                    break;
                }
            }
        }
        if !confirmed {
            return Err(PyValueError::new_err(
                "SDK did not confirm the restart edit",
            ));
        }
        self.confirm()
    }
}
